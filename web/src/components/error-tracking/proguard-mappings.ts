// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The section's DOM id; symbolication notices link to it. */
export const PROGUARD_SECTION_ID = 'proguard-mappings'

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i

/** How often a page waiting for a mapping asks whether it arrived. */
export const WAIT_POLL_MS = 10_000

/**
 * The mapping a crash is waiting for and the group to return to, from
 * `?mapping=<uuid>&from=<group id>`. Anything malformed is ignored.
 */
export function waitingFor(params: URLSearchParams): {
  uuid: string | null
  fromGroupId: number | null
} {
  const raw = params.get('mapping')?.trim().toLowerCase() ?? ''
  const uuid = UUID.test(raw) ? raw : null
  const from = Number(params.get('from'))
  return {
    uuid,
    fromGroupId: uuid && Number.isSafeInteger(from) && from > 0 ? from : null,
  }
}

/** The upload commands, with this server, the project and the UUID filled in. */
export function uploadCommands(
  origin: string,
  projectSlug: string,
  uuid: string | null
): { sentryCli: string; gradle: string } {
  const uuidFlag = uuid ? ` \\\n  --uuid ${uuid}` : ''
  return {
    sentryCli: `SENTRY_URL=${origin} sentry-cli upload-proguard \\
  --auth-token YOUR_BUILD_TOKEN \\
  --org temps --project ${projectSlug}${uuidFlag} \\
  app/build/outputs/mapping/release/mapping.txt`,
    gradle: `// build.gradle.kts, with the io.sentry.android.gradle plugin applied
sentry {
    org.set("temps")
    projectName.set("${projectSlug}")
    includeProguardMapping.set(true)
    autoUploadProguardMapping.set(true)
}

// Then build with this server and a build token:
// SENTRY_URL=${origin} SENTRY_AUTH_TOKEN=YOUR_BUILD_TOKEN ./gradlew assembleRelease`,
  }
}
