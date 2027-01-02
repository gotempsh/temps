// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { registerEnglish } from './text'

// Preloaded for every `bun test` run (see `bunfig.toml`): the English texts
// are there from the start, so a test renders a page without waiting for the
// download a browser makes.
registerEnglish()
