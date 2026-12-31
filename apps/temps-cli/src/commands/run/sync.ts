// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * One sync of a sandbox's changes into the local checkout.
 *
 * 1. If an earlier sync applied a patch locally but could not record its
 *    sync point in the sandbox, record it now; until that works nothing
 *    else is synced, since the same patch would come back and not apply.
 *    A sync cut off while applying (its record written just before) is
 *    settled first: kept when its patch is in the checkout, dropped if not.
 * 2. The sandbox writes the patch since the sync point as pieces; they are
 *    streamed into a temporary file while their size and git hash are
 *    checked, so memory stays at one piece whatever the size.
 * 3. If the checkout is still on the revision the sandbox works for, the
 *    patch is applied from that file and the sync point moves forward.
 *
 * Sandbox access comes in through {@link SandboxOps}, so the whole sequence
 * runs in tests against a local directory.
 */

import {
  closeSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'

import {
  advanceScript,
  applyPatchFile,
  blobHasher,
  branchMismatch,
  parsePullOutput,
  patchCheckoutState,
  pullCleanupScript,
  pullOutDir,
  pullScript,
  type WorkspaceIdentity,
  writeAll,
} from './workspace.js'

export interface SandboxOps {
  /**
   * `mustFinish`: a step that runs even after the sync was cancelled (it
   * records what was already applied, or cleans up), bounded on its own.
   */
  exec(script: string, mustFinish?: boolean): Promise<{ exit_code: number; stdout: string; stderr: string }>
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
  /** Cancels the sync; checked last before anything is applied to the checkout. */
  signal?: AbortSignal
}

/** Where a patch that did not apply is kept: one copy per sandbox, next to its pending sync point. */
export function conflictPatchFile(pendingFile: string): string {
  return `${pendingFile.replace(/\.tree$/, '')}.conflict.patch`
}

/**
 * The record of a patch being applied: the sync point it leads to, and a
 * copy of the patch. Written before the checkout is touched, so an apply
 * whose sync point could not be saved afterwards is never lost.
 */
export function applyingFiles(pendingFile: string): { tree: string; patch: string } {
  return { tree: `${pendingFile}.applying`, patch: `${pendingFile}.applying.patch` }
}

/**
 * Settle a record left by a sync that stopped while applying: its sync
 * point becomes the pending one when the patch is in the checkout, and is
 * dropped when it is not (the sync point did not move, so the next pull
 * brings the same changes again). Returns a reason when it cannot be
 * settled yet; the record is then kept for the next sync.
 */
function settleApplying(o: SyncOptions): string | null {
  const rec = applyingFiles(o.pendingFile)
  if (!existsSync(rec.tree)) {
    rmSync(rec.patch, { force: true })
    return null
  }
  if (!existsSync(o.pendingFile) && existsSync(rec.patch)) {
    // Only the checkout the patch was applied to can show whether it is
    // there; on another revision the check would say no and lose the record.
    const moved = branchMismatch(o.ws, o.sandboxId)
    if (moved) return moved
    // Proof, not a guess: the checkout must be exactly as the patch found
    // it or exactly as it leaves it. A reverse check passes both ways when
    // lines repeat; a patch applied over local edits matches neither side.
    let state: 'before' | 'after' | 'neither'
    try {
      state = patchCheckoutState(o.ws.root, rec.patch)
    } catch (e) {
      return `could not check whether the last interrupted sync was applied (${(e as Error).message})`
    }
    if (state === 'after') {
      renameSync(rec.tree, o.pendingFile)
      rmSync(rec.patch, { force: true })
      return null
    }
    if (state === 'neither') {
      return (
        `the last sync was interrupted while applying, and the files it changes match neither their state before ` +
        `it nor after it (they have local edits), so whether its changes are in the checkout cannot be told. ` +
        `Check them against ${rec.patch} (apply it with ` +
        `\`git apply --3way ${rec.patch}\` if they are missing), then run \`temps sandbox pull --mark-synced\``
      )
    }
  }
  rmSync(rec.tree, { force: true })
  rmSync(rec.patch, { force: true })
  return null
}

/** Returns true when the checkout is in sync with the sandbox afterwards. */
export async function syncOnce(ops: SandboxOps, o: SyncOptions): Promise<boolean> {
  const unsettled = settleApplying(o)
  if (unsettled) {
    o.log(`temps run: not syncing ${o.sandboxId} yet: ${unsettled}; it is retried on the next sync.`)
    return false
  }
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
    if (o.signal?.aborted) {
      if (header.size > 0) o.log(`temps run: the sync of ${o.sandboxId} was cancelled before applying anything.`)
      return false
    }
    const conflictFile = conflictPatchFile(o.pendingFile)
    const rec = applyingFiles(o.pendingFile)
    if (header.size > 0) {
      // Recorded before the checkout changes: if anything after the apply
      // fails (saving the pending sync point, the process itself), the next
      // sync finds this record and settles it instead of pulling changes
      // whose earlier part is already applied. The patch copy first, so a
      // record is never there without it.
      mkdirSync(dirname(o.pendingFile), { recursive: true, mode: 0o700 })
      copyFileSync(patchFile, rec.patch)
      // Whole or not at all: a cut-off record would name no sync point.
      writeFileSync(`${rec.tree}.tmp`, `${header.tree}\n`, { mode: 0o600 })
      renameSync(`${rec.tree}.tmp`, rec.tree)
    }
    let applied: ReturnType<typeof applyPatchFile>
    try {
      applied = applyPatchFile(o.ws.root, patchFile, conflictFile)
    } catch (e) {
      settleApplying(o)
      throw e
    }
    // Partly applied: the record stays, tying the patch to its sync point,
    // until the checkout is whole again or the user marks it synced.
    if (!applied.ok && !applied.partial) {
      rmSync(rec.tree, { force: true })
      rmSync(rec.patch, { force: true })
    }
    if (!(o.quiet && applied.repeated) && (!o.quiet || header.size > 0)) o.log(`temps run: ${applied.message}`)
    if (applied.ok) rmSync(conflictFile, { force: true })
    if (!applied.ok) return false
    if (header.size > 0) {
      // The pending sync point is kept until the sandbox confirms it moved:
      // a thrown request (lost connection, timeout) must not leave the
      // applied patch to come back.
      renameSync(rec.tree, o.pendingFile)
      rmSync(rec.patch, { force: true })
      let failure: string
      try {
        // Applied: recorded even if the sync is being cancelled.
        const adv = await ops.exec(advanceScript(o.workDir, header.tree), true)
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
    await ops.exec(pullCleanupScript(outDir), true).catch(() => undefined)
    rmSync(local, { recursive: true, force: true })
  }
}
