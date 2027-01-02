// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Check, Languages } from 'lucide-react'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { LOCALES, localeInfo, useLocale, useText, type Locale } from '@/i18n'
import { cn } from '@/lib/utils'

/** Every language by its own name, whatever language the console is in. */
function LanguageItems() {
  const t = useText('shell')
  const { locale, setLocale } = useLocale()
  const choose = async (next: Locale) => {
    if (next === locale) return
    try {
      await setLocale(next)
    } catch {
      toast.error(t('language.failed', { language: localeInfo(next).name }), {
        description: t('language.failedDetail'),
      })
    }
  }
  return LOCALES.map(({ tag, name, complete }) => (
    <DropdownMenuItem
      key={tag}
      aria-current={tag === locale || undefined}
      onSelect={() => void choose(tag)}
    >
      <Check className={cn('size-4', tag !== locale && 'invisible')} />
      <span lang={tag} className="flex-1">
        {name}
      </span>
      {!complete && (
        <span className="text-xs text-muted-foreground">
          {t('language.preview')}
        </span>
      )}
    </DropdownMenuItem>
  ))
}

/** The languages, nested under the account menu. */
export function LanguageSubmenu() {
  const t = useText('shell')
  return (
    <DropdownMenuSub>
      <DropdownMenuSubTrigger>
        <Languages />
        <span>{t('language.title')}</span>
      </DropdownMenuSubTrigger>
      <DropdownMenuSubContent className="max-h-(--radix-dropdown-menu-content-available-height) min-w-48 overflow-y-auto">
        <LanguageItems />
      </DropdownMenuSubContent>
    </DropdownMenuSub>
  )
}

/**
 * The languages behind a button, where there is no account menu: the pages
 * before sign-in, and the menu on a phone.
 */
export function LanguageButton({
  className,
  contentClassName,
  iconOnly = false,
}: {
  className?: string
  contentClassName?: string
  iconOnly?: boolean
}) {
  const t = useText('shell')
  const { name } = localeInfo(useLocale().locale)
  const title = t('language.title')
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size={iconOnly ? 'icon' : 'sm'}
          className={cn('shrink-0 text-muted-foreground', className)}
          aria-label={`${title}: ${name}`}
          title={title}
        >
          <Languages className="size-4" />
          {!iconOnly && <span>{name}</span>}
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align="end"
        className={cn(
          'max-h-(--radix-dropdown-menu-content-available-height) min-w-48 overflow-y-auto',
          contentClassName
        )}
      >
        <LanguageItems />
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
