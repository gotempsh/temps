// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** A Rust source file imported as its text (`with { type: "text" }`). */
declare module "*.rs" {
  const text: string;
  export default text;
}
