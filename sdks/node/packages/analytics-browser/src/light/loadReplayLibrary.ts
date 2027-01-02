// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Replaces `loadReplayLibrary` from `@temps-sdk/analytics-core` in
 * `temps.light.min.js` only (see `scripts/build-light.mjs`). A classic script
 * has no bundler to split the replay library into a chunk, so this adds
 * `temps.recorder.min.js`, published next to it, as a second script tag.
 */

/** What `temps.recorder.min.js` assigns to `window.__TEMPS_REPLAY__`. */
interface ReplayLibrary {
  record: unknown;
  pack: unknown;
}

/** SRI hash of the `temps.recorder.min.js` built together with this script. */
declare const __TEMPS_RECORDER_INTEGRITY__: string;

const RECORDER_FILE = "temps.recorder.min.js";

// Only set while the script is being evaluated, so it is read here.
const ownTag =
  typeof document === "undefined" ? null : (document.currentScript as HTMLScriptElement | null);

function loaded(): ReplayLibrary | undefined {
  return (window as unknown as { __TEMPS_REPLAY__?: ReplayLibrary }).__TEMPS_REPLAY__;
}

function addRecorderScript(): Promise<ReplayLibrary> {
  return new Promise((resolve, reject) => {
    const src = ownTag?.src;
    if (!src) {
      reject(new Error(`cannot locate ${RECORDER_FILE}: load temps.light.min.js with a <script src>`));
      return;
    }
    const url = new URL(RECORDER_FILE, src).href;
    const script = document.createElement("script");
    const fail = (): void => {
      script.remove();
      reject(
        new Error(
          `could not load ${url}. Serve it next to temps.light.min.js and allow it in script-src, or use temps.min.js, which needs no second file`
        )
      );
    };
    script.onload = (): void => {
      const library = loaded();
      if (library) resolve(library);
      else fail();
    };
    script.onerror = fail;
    // The page's content security policy may require its nonce.
    if (ownTag.nonce) script.nonce = ownTag.nonce;
    if (ownTag.crossOrigin !== null) script.crossOrigin = ownTag.crossOrigin;
    // A page that pins this script by hash gets the same guarantee for the
    // second one. Without a pin the two may come from different releases (a
    // cached `@latest`), so the hash is not enforced.
    if (ownTag.integrity) script.integrity = __TEMPS_RECORDER_INTEGRITY__;
    script.src = url;
    document.head.appendChild(script);
  });
}

let loading: Promise<ReplayLibrary> | null = null;

export function loadReplayLibrary(): Promise<ReplayLibrary> {
  const ready = loaded();
  if (ready) return Promise.resolve(ready);
  loading ??= addRecorderScript().catch((error: unknown) => {
    loading = null; // a later start may try again
    throw error;
  });
  return loading;
}
