// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type { AreaTranslator } from '@/i18n'

/** What a password needs; each is named by `password.rule.<id>` in `auth`. */
export const PASSWORD_REQUIREMENTS = [
  {
    id: 'length',
    test: (password: string) => password.length >= 8 && password.length <= 128,
  },
  {
    id: 'uppercase',
    test: (password: string) => /[A-Z]/.test(password),
  },
  {
    id: 'lowercase',
    test: (password: string) => /[a-z]/.test(password),
  },
  {
    id: 'number',
    test: (password: string) => /[0-9]/.test(password),
  },
  {
    id: 'special',
    test: (password: string) => /[^a-zA-Z0-9]/.test(password),
  },
] as const

/** The password field of a form, its messages in the console's language. */
export const passwordSchemaFor = (t: AreaTranslator<'auth'>) =>
  z
    .string()
    .min(8, t('password.error.short'))
    .max(128, t('password.error.long'))
    .regex(/[A-Z]/, t('password.error.uppercase'))
    .regex(/[a-z]/, t('password.error.lowercase'))
    .regex(/[0-9]/, t('password.error.number'))
    .regex(/[^a-zA-Z0-9]/, t('password.error.special'))

export function passwordRequirementResults(password: string) {
  return PASSWORD_REQUIREMENTS.map((requirement) => ({
    ...requirement,
    met: requirement.test(password),
  }))
}

const PASSWORD_ALPHABETS = {
  uppercase: 'ABCDEFGHJKLMNPQRSTUVWXYZ',
  lowercase: 'abcdefghijkmnopqrstuvwxyz',
  number: '23456789',
  special: '!@#$%^&*_-+=',
} as const

const PASSWORD_CHARACTERS = Object.values(PASSWORD_ALPHABETS).join('')

function secureRandomIndex(length: number): number {
  const maximum = Math.floor(256 / length) * length
  const randomByte = new Uint8Array(1)

  do {
    crypto.getRandomValues(randomByte)
  } while (randomByte[0] >= maximum)

  return randomByte[0] % length
}

/** Generate a copy-friendly password with every server-required character class. */
export function generateCompliantPassword(length = 20): string {
  if (length < 8 || length > 128) {
    throw new RangeError('Password length must be between 8 and 128 characters')
  }

  const characters = Object.values(PASSWORD_ALPHABETS).map(
    (alphabet) => alphabet[secureRandomIndex(alphabet.length)]
  )
  while (characters.length < length) {
    characters.push(
      PASSWORD_CHARACTERS[secureRandomIndex(PASSWORD_CHARACTERS.length)]
    )
  }

  for (let index = characters.length - 1; index > 0; index -= 1) {
    const swapIndex = secureRandomIndex(index + 1)
    ;[characters[index], characters[swapIndex]] = [
      characters[swapIndex],
      characters[index],
    ]
  }

  return characters.join('')
}
