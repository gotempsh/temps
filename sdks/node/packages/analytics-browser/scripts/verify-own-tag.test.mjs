// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// Loads every built CDN script in a page (jsdom) from differently written
// tags, and checks which attributes it used by what it stores and sends.

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { afterEach, test } from 'node:test';
import { JSDOM, ResourceLoader } from 'jsdom';

const dist = new URL('../dist/', import.meta.url);
// Every script that boots itself. The recorder is only a library.
const scripts = readdirSync(dist).filter((name) => /^temps\..*js$/.test(name) && !name.includes('recorder'));
assert.ok(scripts.includes('temps.min.js'), 'build the package first');

const VISITOR = 'left-by-an-earlier-visit';
const COOKIELESS = 'data-cookieless="true"';
const OTHER_VENDOR = '<script data-domain="other.example.test"></script>';

let pages = [];
afterEach(() => {
  for (const dom of pages) dom.window.close();
  pages = [];
});

/** Opens a page with `head` and returns it once the tracker sent something. */
async function open(head, { stored = {}, afterLoad } = {}) {
  const sent = [];
  class Cdn extends ResourceLoader {
    fetch(url) {
      const file = new URL(url).pathname.split('/').pop();
      return Object.assign(Promise.resolve(readFileSync(new URL(file, dist))), { abort() {} });
    }
  }
  const dom = new JSDOM(`<!doctype html><head>${head}</head><body><p>Hello</p></body>`, {
    url: 'https://shop.example.test/',
    runScripts: 'dangerously',
    resources: new Cdn(),
    pretendToBeVisual: true,
    beforeParse(window) {
      for (const [key, value] of Object.entries(stored)) window.localStorage.setItem(key, value);
      window.fetch = async (url, init) => {
        sent.push({ path: String(url), body: JSON.parse(init?.body ?? '{}') });
        return { ok: true, status: 200, json: async () => ({}) };
      };
    },
  });
  pages.push(dom);
  if (afterLoad) {
    await new Promise((resolve) => dom.window.addEventListener('load', resolve, { once: true }));
    afterLoad(dom.window);
  }
  const deadline = Date.now() + 10_000;
  while (!sent.some(({ body }) => body.event_name === 'page_view')) {
    assert.ok(Date.now() < deadline, 'timed out waiting for the page view');
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  return { window: dom.window, sent };
}

function assertStoresNothing({ window, sent }) {
  assert.deepEqual(Object.keys(window.localStorage), []);
  assert.deepEqual(Object.keys(window.sessionStorage), []);
  assert.equal(window.document.cookie, '');
  for (const { path, body } of sent) {
    assert.ok(!('visitorId' in body), `${path} sent a visitor id`);
    assert.ok(!('sessionId' in body), `${path} sent a session id`);
  }
}

function assertStoresIds({ window, sent }) {
  const visitor = window.localStorage.getItem('temps_visitor_id');
  assert.ok(visitor);
  assert.equal(sent[0].body.visitorId, visitor);
  assert.ok(sent[0].body.sessionId);
}

const domains = ({ sent }) => sent.filter(({ body }) => body.event_name === 'page_view').map(({ body }) => body.domain);

for (const name of scripts) {
  const src = `src="https://cdn.example.test/${name}"`;
  const plain = (attributes = '') => `<script ${src} ${attributes}></script>`;
  // jsdom runs no module scripts, so the code is run with no current script,
  // which is all a module sees of its tag.
  const runAsModule = { afterLoad: (window) => window.eval(readFileSync(new URL(name, dist), 'utf8')) };
  const moduleTag = (attributes) => `<script type="module" ${src} ${attributes}></script>`;

  test(`${name}: data-cookieless stores and sends no id, however the tag is loaded`, async () => {
    for (const mode of ['', 'defer', 'async']) {
      assertStoresNothing(await open(`<script ${mode} ${src} ${COOKIELESS}></script>`));
    }
    assertStoresNothing(await open(
      `<script>const s = document.createElement('script'); s.src = 'https://cdn.example.test/${name}';
       s.dataset.cookieless = 'true'; document.head.append(s)</script>`,
    ));
  });

  test(`${name}: data-cookieless on a plain tag deletes the ids of an earlier visit`, async () => {
    assertStoresNothing(await open(plain(COOKIELESS), {
      stored: { temps_visitor_id: VISITOR, temps_session_id: 'old', temps_session_last_seen: String(Date.now()) },
    }));
  });

  test(`${name}: without data-cookieless the ids are stored as before`, async () => {
    assertStoresIds(await open(plain()));
    assertStoresIds(await open(plain('data-cookieless="false"')));
    const returning = await open(plain(), { stored: { temps_visitor_id: VISITOR } });
    assert.equal(returning.sent[0].body.visitorId, VISITOR);
  });

  test(`${name}: a plain tag's other attributes are used too`, async () => {
    const page = await open(plain('data-auto-track-pageviews="false"'), {
      afterLoad: (window) => window.temps.trackPageview(),
    });
    assert.deepEqual(domains(page), ['shop.example.test'], 'only the page view sent by hand');
  });

  test(`${name}: another vendor's tag does not replace our own`, async () => {
    const page = await open(plain(COOKIELESS) + OTHER_VENDOR);
    assertStoresNothing(page);
    assert.deepEqual(domains(page), ['shop.example.test']);
  });

  test(`${name}: two tags on one page each use their own attributes`, async () => {
    const page = await open(plain('data-domain="a.test"') + plain('data-domain="b.test"'));
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.deepEqual(domains(page), ['a.test', 'b.test']);
  });

  test(`${name}: a plain tag without options still finds them on another tag`, async () => {
    assertStoresNothing(await open(`${plain()}<script data-temps ${COOKIELESS}></script>`));
    assert.deepEqual(domains(await open(`${plain()}<script data-domain="c.test"></script>`)), ['c.test']);
  });

  test(`${name}: a module finds data-cookieless, and data-temps marks any other option`, async () => {
    assertStoresNothing(await open(moduleTag(COOKIELESS) + OTHER_VENDOR, runAsModule));
    const marked = await open(moduleTag('data-temps data-domain="d.test"') + OTHER_VENDOR, runAsModule);
    assertStoresIds(marked);
    assert.deepEqual(domains(marked), ['d.test']);
    // Nothing says where the options are: the defaults stay as they were.
    assertStoresIds(await open(moduleTag(''), runAsModule));
  });
}
