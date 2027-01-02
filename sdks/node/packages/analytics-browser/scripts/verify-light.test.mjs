// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// Loads the built CDN scripts in a page (jsdom) the way a site does, and
// watches which files they request and what they send.

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { afterEach, test } from 'node:test';
import { JSDOM, ResourceLoader, VirtualConsole } from 'jsdom';

const CDN = 'https://cdn.example.test/pkg@1/dist/';
const RECORDER = `${CDN}temps.recorder.min.js`;
const dist = (name) => readFile(new URL(`../dist/${name}`, import.meta.url));
/** Attribute names and messages that only the replay library contains. */
const LIBRARY = /rrweb|rr_dataURL|rr_scrollLeft/;

let open = [];
afterEach(() => {
  for (const page of open) page.dom.window.close();
  open = [];
});

/** `recorder`: 'ok', 'fail', or a promise to wait for before answering. */
async function load(script, attributes = '', recorder = 'ok') {
  const files = [];
  const sent = [];
  const warnings = [];
  class Cdn extends ResourceLoader {
    fetch(url) {
      files.push(url);
      // jsdom aborts what is still loading when the page closes.
      return Object.assign(this.answer(url), { abort() {} });
    }
    async answer(url) {
      if (url === RECORDER && (await recorder) === 'fail') throw new Error('blocked');
      return dist(url.slice(CDN.length));
    }
  }
  const virtualConsole = new VirtualConsole();
  virtualConsole.on('warn', (...args) => warnings.push(args.map(String).join(' ')));
  // `data-temps`: jsdom runs deferred scripts while the document is still
  // loading, when auto.ts cannot use `currentScript`. Browsers do not.
  const dom = new JSDOM(
    `<!doctype html><head><script defer data-temps src="${CDN}${script}" data-ignore-localhost="false" ${attributes}></script></head><body><p>Hello</p></body>`,
    {
      url: 'https://shop.example.test/',
      runScripts: 'dangerously',
      pretendToBeVisual: true,
      resources: new Cdn(),
      virtualConsole,
      beforeParse(window) {
        // jsdom does not reflect these two attributes, as browsers do.
        for (const name of ['integrity', 'nonce']) {
          Object.defineProperty(window.HTMLScriptElement.prototype, name, {
            get() { return this.getAttribute(name) ?? ''; },
            set(value) { this.setAttribute(name, value); },
          });
        }
        window.fetch = async (url, init) => {
          sent.push({ path: String(url), body: init?.body ? JSON.parse(init.body) : null });
          return { ok: true, status: 201, json: async () => ({}) };
        };
      },
    },
  );
  const page = { dom, window: dom.window, files, sent, warnings };
  open.push(page);
  await until(() => page.window.temps, 'the script to start');
  return page;
}

async function until(check, what) {
  const deadline = Date.now() + 15_000;
  while (!check()) {
    assert.ok(Date.now() < deadline, `timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}
const pause = () => new Promise((resolve) => setTimeout(resolve, 200));
const count = (page, path) => page.sent.filter((request) => request.path.endsWith(path)).length;
const replayUploads = (page) => count(page, '/session-replay/events');

async function assertRecords(page) {
  await until(() => page.window.localStorage.currentRecordingSessionId, 'a session');
  await until(() => {
    // A navigation uploads the buffer without waiting for the 10 s timer.
    page.window.history.replaceState({}, '', '/');
    return replayUploads(page) > 0;
  }, 'the recording to be uploaded');
}

test('the light script does not contain the replay library, the others do', async () => {
  assert.doesNotMatch(String(await dist('temps.light.min.js')), LIBRARY);
  assert.match(String(await dist('temps.recorder.min.js')), LIBRARY);
  assert.match(String(await dist('temps.min.js')), LIBRARY);
});

test('recording off: no second file is requested, and analytics is sent', async () => {
  const page = await load('temps.light.min.js');
  await until(() => count(page, '/event') > 0, 'the page view');
  await pause();
  assert.deepEqual(page.files, [`${CDN}temps.light.min.js`]);
  assert.equal(count(page, '/session-replay/init'), 0);
});

test('recording on: the library is loaded from next to the script, and records', async () => {
  const page = await load('temps.light.min.js', 'data-session-recording="true"');
  await assertRecords(page);
  assert.deepEqual(page.files, [`${CDN}temps.light.min.js`, RECORDER]);
  assert.deepEqual(page.warnings, []);
});

test('temps.min.js records with no second file, as it always did', async () => {
  const page = await load('temps.min.js', 'data-session-recording="true"');
  await assertRecords(page);
  assert.deepEqual(page.files, [`${CDN}temps.min.js`]);
});

test('an opt-out while the library is downloading records nothing', async () => {
  let arrive;
  const page = await load(
    'temps.light.min.js',
    'data-session-recording="true"',
    new Promise((resolve) => { arrive = resolve; }),
  );
  await until(() => page.files.includes(RECORDER), 'the download to start');
  page.window.temps.disableSessionRecording();
  arrive();
  await until(() => page.window.__TEMPS_REPLAY__, 'the download to end');
  await pause();
  assert.equal(count(page, '/session-replay/init'), 0);
  assert.equal(replayUploads(page), 0);
});

test('a blocked library leaves analytics working and says once what to do', async () => {
  const page = await load('temps.light.min.js', 'data-session-recording="true"', 'fail');
  await until(() => page.warnings.length > 0, 'the warning');
  page.window.history.pushState({}, '', '/second');
  await until(() => page.files.filter((file) => file === RECORDER).length === 2, 'another attempt');
  await pause();
  assert.equal(page.warnings.length, 1);
  assert.equal(count(page, '/session-replay/init'), 0, 'no empty replay is left on the server');
  assert.match(page.warnings[0], new RegExp(RECORDER.replaceAll('.', '\\.')));
  assert.match(page.warnings[0], /script-src.*temps\.min\.js/);
  const before = count(page, '/event');
  await page.window.temps.trackEvent('signup');
  assert.equal(count(page, '/event'), before + 1);
  assert.equal(page.window.document.querySelectorAll('script').length, 1, 'failed tags are removed');
});

test("the second script carries the page's nonce, CORS mode and a matching hash", async () => {
  const hash = `sha384-${createHash('sha384').update(await dist('temps.recorder.min.js')).digest('base64')}`;
  const tag = (page) => page.window.document.querySelector(`script[src="${RECORDER}"]`);

  const pinned = await load(
    'temps.light.min.js',
    'data-session-recording="true" nonce="n0nce" crossorigin="anonymous" integrity="sha384-page"',
  );
  await until(() => tag(pinned), 'the second script');
  assert.equal(tag(pinned).integrity, hash);
  assert.equal(tag(pinned).crossOrigin, 'anonymous');
  assert.equal(tag(pinned).nonce, 'n0nce');

  const plain = await load('temps.light.min.js', 'data-session-recording="true"');
  await until(() => tag(plain), 'the second script');
  assert.equal(tag(plain).integrity, '');
  assert.equal(tag(plain).crossOrigin, null);
});
