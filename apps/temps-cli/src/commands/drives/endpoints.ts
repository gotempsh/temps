// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps drives` commands that map one to one onto an API operation, declared
 * as typed tables (see `src/lib/endpoint.ts`).
 *
 * A drive is a directory backed by an S3 source that several sandboxes, on
 * several machines, mount at once: `temps sandbox create --drive <name>`.
 */

import type { Command } from 'commander'
import {
  createDrive,
  deleteDrive,
  drivesCapability,
  getDrive,
  listDrives,
} from '../../api/sdk.gen.js'
import { endpoint, topGroup } from '../../lib/endpoint.js'

export function registerDrivesEndpoints(program: Command): void {
  const group = topGroup(
    program,
    'drives',
    'Directories backed by S3 that several sandboxes mount at once',
  )

  endpoint(group, listDrives, {
    name: "list",
    description: "List your drives",
    query: {
      page: { kind: 'int', help: "Page number (default: 1)" },
      page_size: { kind: 'int', help: "Drives per page (default: 20, max: 100)" },
    },
  })

  endpoint(group, createDrive, {
    name: "create",
    description: "Create a drive in an S3 source's bucket",
    body: {
      name: { kind: 'string!', help: "2-64 characters of a-z, 0-9, '_', '.', '-'; sandboxes attach the drive by this name" },
      s3_source_id: { kind: 'int', help: "S3 source that holds the files; optional with one source or a default one" },
    },
  })

  endpoint(group, getDrive, {
    name: "show",
    description: "Show a drive and the sandboxes that attach it",
    path: { drive: 'string' },
  })

  endpoint(group, deleteDrive, {
    name: "delete",
    description: "Delete a drive's record; its files stay in the bucket",
    path: { drive: 'string' },
    confirm: "This deletes the drive. Its files stay in the bucket until you remove them there.",
  })

  endpoint(group, drivesCapability, {
    name: "capability",
    description: "Whether drives can be used here, and what is missing when not",
    query: {
      node_id: { kind: 'int', help: "Worker node to ask about (default: the control plane)" },
    },
  })
}
