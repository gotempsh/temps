// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useEffect, useState } from 'react'
import { Link, useParams } from 'react-router'
import { useQuery } from '@tanstack/react-query'
import { Button } from '@temps-sdk/ui'
import { PageContainer, PageHeader } from '@temps-sdk/ds'
import type { IssuedAgentKeyResponse } from '@/api/client'
import { getAccessVaultGeneralOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  AgentKeyForm,
  type AgentKeyIssuedContext,
} from '@/components/service-access/AgentKeyForm'
import { AgentKeyIssued } from '@/components/service-access/AgentKeyIssued'
import { agentKeysPath } from '@/components/service-access/agent-keys'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'

/** Issue an agent key for one of this vault's bundles, from the vault. */
export default function AgentKeyIssuePage() {
  usePageTitle('Issue agent key')
  const { vaultId = '' } = useParams()
  const back = agentKeysPath(vaultId)
  const vault = useQuery({
    ...getAccessVaultGeneralOptions({ path: { vault_id: vaultId } }),
    enabled: vaultId !== '',
  })
  const [issued, setIssued] = useState<{
    key: IssuedAgentKeyResponse
    context: AgentKeyIssuedContext
  }>()
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Vault', href: '/vault' },
      { label: vault.data?.vault.name ?? 'Vault', href: back },
      { label: 'Issue agent key' },
    ])
    return () => setBreadcrumbs([])
  }, [setBreadcrumbs, back, vault.data?.vault.name])
  return (
    <PageContainer width="form" innerClassName="space-y-6">
      <PageHeader title="Issue agent key" />
      {issued ? (
        <AgentKeyIssued
          issued={issued.key}
          context={issued.context}
          done={
            <Button asChild>
              <Link to={back}>Back to vault</Link>
            </Button>
          }
        />
      ) : (
        <AgentKeyForm
          vaultId={vaultId}
          cancel={
            <Button variant="outline" asChild>
              <Link to={back}>Cancel</Link>
            </Button>
          }
          onIssued={(key, context) => setIssued({ key, context })}
        />
      )}
    </PageContainer>
  )
}
