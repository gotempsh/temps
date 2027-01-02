// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The session-replay library: about 60 KB gzipped, four fifths of the whole
 * SDK. Nothing may import this module statically (`import type` is fine), or
 * every visitor downloads it again even with recording off. Use
 * `loadReplayLibrary()`.
 */
export { record } from "rrweb";
export { pack } from "@rrweb/packer";
