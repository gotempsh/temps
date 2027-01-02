// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type { AreaTranslator } from '@/i18n'

/**
 * Email field for signing in to, or recovering, an account that already
 * exists. Deliberately lenient: the server decides whether the account
 * exists, so the form only catches obvious typos. `z.email()` requires a dot
 * in the domain and so refused `admin@localhost`, the administrator that
 * `temps start` creates for a local install.
 */
export const signInEmailSchemaFor = (t: AreaTranslator<'auth'>) =>
  z
    .string()
    .trim()
    .min(1, t('email.error.empty'))
    .regex(/^[^\s@]+@[^\s@]+$/, t('email.error.invalid'))
