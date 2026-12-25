// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { RouteUserWithRoles } from '@/api/client'
import { updateUserMutation } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { zodResolver } from '@hookform/resolvers/zod'
import { isApprovalRequired } from '@/lib/approvals'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { useMutation } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

const formSchema = z.object({
  name: z.string().min(2, 'Name must be at least 2 characters'),
  email: z.string().email('Invalid email address'),
})

type FormValues = z.infer<typeof formSchema>

interface UserEditDialogProps {
  user: {
    id: number
    name: string
    email: string
  }
  open: boolean
  onOpenChange: (open: boolean) => void
  onEdit: (user: RouteUserWithRoles) => void
}

export function UserEditDialog({
  user,
  open,
  onOpenChange,
  onEdit,
}: UserEditDialogProps) {
  const form = useForm<FormValues>({
    resolver: zodResolver(formSchema),
    defaultValues: {
      name: user.name,
      email: user.email,
    },
  })

  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const { mutate: updateUser, isPending } = useMutation({
    ...updateUserMutation(),
    meta: {
      errorTitle: 'Failed to update user',
    },
    onSuccess: (data) => {
      toast.success('User updated successfully')
      onEdit(data)
      onOpenChange(false)
    },
    onError: (error, variables, _onMutateResult, context) => {
      // A new email address may wait for a second person; the app-wide
      // notice has said so, and there is nothing left to edit here.
      if (isApprovalRequired(error)) {
        onOpenChange(false)
        return
      }
      if (handleSensitiveActionError(error, () => updateUser(variables))) return
      announceMutationFailure(
        error as { title?: string; detail?: string },
        context
      )
    },
  })

  function onSubmit(data: FormValues) {
    updateUser({
      path: {
        user_id: user.id,
      },
      // The API names the field `username`, as on create.
      body: { email: data.email, username: data.name },
    })
  }

  return (
    <>
      {/* Beside this dialog: it submits a form of its own. */}
      {verificationDialog}
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Edit user</DialogTitle>
            <DialogDescription>
              Update user information. The user will receive an email if their
              email address is changed.
            </DialogDescription>
          </DialogHeader>
          <Form {...form}>
            <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-4">
              <FormField
                control={form.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Name</FormLabel>
                    <FormControl>
                      <Input {...field} />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={form.control}
                name="email"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Email</FormLabel>
                    <FormControl>
                      <Input {...field} type="email" />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <DialogFooter>
                <Button
                  variant="outline"
                  type="button"
                  onClick={() => onOpenChange(false)}
                >
                  Cancel
                </Button>
                <Button type="submit" disabled={isPending}>
                  {isPending && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Save
                </Button>
              </DialogFooter>
            </form>
          </Form>
        </DialogContent>
      </Dialog>
    </>
  )
}
