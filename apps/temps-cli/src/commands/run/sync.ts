// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * One sync of a sandbox's changes into the local checkout.
 *
 * 1. If an earlier sync applied a patch locally but could not record its
 *    sync point in the sandbox, record it now; until that works nothing
 *    else is synced, since the same patch would come back and not apply.
 * 2. The sandbox writes the patch since the sync point as pieces; they are
 *    streamed into a temporary file while their size and git hash are
 *    checked, so memory stays at one piece whatever the size.
 * 3. If the checkout is still on the revision the sandbox works for, the
 *    patch is applied from that file and the sync point moves forward.
 *
 * Sandbox access comes in through {@link SandboxOps}, so the whole sequence
 * runs in tests against a local directory.
 */

import { closeSync, existsSync, mkdirSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync, writeSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'

import {
  advanceScript,
  applyPatchFile,
  blobHasher,
  branchMismatch,
  parsePullOutput,
  pullCleanupScript,
  pullOutDir,
  pullScript,
  type WorkspaceIdentity,
} from './workspace.js'

export interface SandboxOps {
  exec(script: string): Promise<{ exit_code: number; stdout: string; stderr: string }>
  readFile(path: string): Promise<Buffer>
}

export interface SyncOptions {
  ws: WorkspaceIdentity
  sandboxId: string
  /** The sandbox's work dir. */
  workDir: string
  /** Say nothing when there is nothing to sync (periodic syncs). */
  quiet: boolean
  log: (msg: string) => void
  /** See `pendingSyncFile`. */
  pendingFile: string
  /**
   * For automatic syncs: the sandbox that replaced this one as the
   * checkout's link, or null while this one is still linked.
   */
  superseded?: () => string | null
  /** Where the sandbox writes the pieces (default: a fresh dir under its home). */
  outDir?: string
}

/**
 * Write all of `buf`: `writeSync` may write less (a full disk), and the
 * size and checksum checks cover what was received, not what reached the
 * file. A short write that makes no progress is an error.
 */
export function writeAll(
  fd: number,
  buf: Buffer,
  write: (fd: number, buf: Buffer, offset: number, length: number) => number = (f, b, o, l) => writeSync(f, b, o, l),
): void {
  let off = 0
  while (off < buf.length) {
    const n = write(fd, buf, off, buf.length - off)
    if (n <= 0) throw new Error(`could not write the patch to disk (${off} of ${buf.length} bytes of a piece written)`)
    off += n
  }
}

/** Where a patch that did not apply is kept: one copy per sandbox, next to its pending sync point. */
export function conflictPatchFile(pendingFile: string): string {
  return `${pendingFile.replace(/\.tree$/, '')}.conflict.patch`
}

/** Returns true when the checkout is in sync with the sandbox afterwards. */
export async function syncOnce(ops: SandboxOps, o: SyncOptions): Promise<boolean> {
  if (existsSync(o.pendingFile)) {
    const tree = readFileSync(o.pendingFile, 'utf8').trim()
    const adv = await ops.exec(advanceScript(o.workDir, tree))
    if (adv.exit_code !== 0) {
      o.log(
        `temps run: not syncing yet: the sync point of the last applied changes is still not recorded in ` +
          `${o.sandboxId} (${adv.stderr.trim()}); it is retried on the next sync.`,
      )
      return false
    }
    rmSync(o.pendingFile, { force: true })
  }

  const outDir = o.outDir ?? pullOutDir()
  const local = mkdtempSync(join(tmpdir(), 'temps-run-pull-'))
  try {
    const res = await ops.exec(pullScript(o.workDir, outDir))
    if (res.exit_code !== 0) {
      o.log(`temps run: could not read changes from ${o.sandboxId}: ${res.stderr.trim()}`)
      return false
    }
    const header = parsePullOutput(res.stdout)
    const patchFile = join(local, 'patch')
    const hash = blobHasher(header.size, header.hash)
    let received = 0
    const fd = openSync(patchFile, 'w', 0o600)
    try {
      for (const part of header.parts) {
        const piece = await ops.readFile(`${outDir}/${part}`)
        writeAll(fd, piece)
        hash.update(piece)
        received += piece.length
      }
    } finally {
      closeSync(fd)
    }
    if (received !== header.size) {
      o.log(`temps run: the patch from ${o.sandboxId} is incomplete (${received} of ${header.size} bytes); nothing was applied.`)
      return false
    }
    if (hash.digest('hex') !== header.hash) {
      o.log(`temps run: the patch from ${o.sandboxId} does not match its checksum; nothing was applied.`)
      return false
    }

    // The sandbox holds work for one revision. If the checkout moved to
    // another one meanwhile, applying would put that work on the wrong
    // branch, and recording the sync point would lose it for the right one.
    const moved = branchMismatch(o.ws, o.sandboxId)
    if (moved) {
      if (header.size > 0) o.log(`temps run: not applying the sandbox's changes: ${moved}`)
      return false
    }
    const replacement = o.superseded?.()
    if (replacement) {
      if (header.size > 0) {
        o.log(
          `temps run: not applying ${o.sandboxId}'s changes: ${replacement} replaced it as this directory's sandbox. ` +
            `Apply them with \`temps sandbox pull --sandbox ${o.sandboxId}\`.`,
        )
      }
      return false
    }
    const conflictFile = conflictPatchFile(o.pendingFile)
    const applied = applyPatchFile(o.ws.root, patchFile, conflictFile)
    if (!(o.quiet && applied.repeated) && (!o.quiet || header.size > 0)) o.log(`temps run: ${applied.message}`)
    if (applied.ok) rmSync(conflictFile, { force: true })
    if (!applied.ok) return false
    if (header.size > 0) {
      // Record the pending sync point before asking the sandbox to move it,
      // and drop it only once the sandbox confirms: a thrown request (lost
      // connection, timeout) must not leave the applied patch to come back.
      mkdirSync(dirname(o.pendingFile), { recursive: true, mode: 0o700 })
      writeFileSync(o.pendingFile, `${header.tree}\n`, { mode: 0o600 })
      let failure: string
      try {
        const adv = await ops.exec(advanceScript(o.workDir, header.tree))
        if (adv.exit_code === 0) {
          rmSync(o.pendingFile, { force: true })
          return true
        }
        failure = adv.stderr.trim()
      } catch (e) {
        failure = e instanceof Error ? e.message : String(e)
      }
      o.log(
        `temps run: the changes were applied, but the sync point could not be recorded in ${o.sandboxId} ` +
          `(${failure}); it is recorded before the next sync.`,
      )
      return false
    }
    return true
  } finally {
    await ops.exec(pullCleanupScript(outDir)).catch(() => undefined)
    rmSync(local, { recursive: true, force: true })
  }
}
