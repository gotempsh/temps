// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { Info } from 'lucide-react'
import { Link } from 'react-router'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { PLUGINS_URL } from '@/lib/add-plugin-navigation'

/** In place of a page about plugins that only an administrator can use. */
export function PluginAdminOnly({ title }: { title: string }) {
  return (
    <Alert>
      <Info className="size-4" />
      <AlertTitle>{title}</AlertTitle>
      <AlertDescription>
        <Button asChild variant="outline" size="sm" className="mt-2">
          <Link to={PLUGINS_URL}>All plugins</Link>
        </Button>
      </AlertDescription>
    </Alert>
  )
}
