// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ExternalServiceInfo } from '@/api/client/types.gen'
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { EditServiceForm } from './EditServiceForm'

interface EditServiceDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  service: ExternalServiceInfo
  currentParameters?: Record<string, string> | null
  onSuccess: () => void
  /** A save stored but not applied; the dialog stays open. */
  onSavedNotApplied?: () => void
}

export function EditServiceDialog({
  open,
  onOpenChange,
  service,
  currentParameters,
  onSuccess,
  onSavedNotApplied,
}: EditServiceDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>Edit {service.name}</DialogTitle>
        </DialogHeader>
        {/* Keyed by service: an edit in progress belongs to this service and
            must never carry over to another one this dialog is reused for. */}
        <EditServiceForm
          key={service.id}
          service={service}
          currentParameters={currentParameters}
          onCancel={() => onOpenChange(false)}
          onSavedNotApplied={onSavedNotApplied}
          onSuccess={() => {
            onOpenChange(false)
            onSuccess()
          }}
        />
      </DialogContent>
    </Dialog>
  )
}
