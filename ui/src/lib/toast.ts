import { toast as sonnerToast } from 'svelte-sonner'
import { isSessionExpiredError } from '$lib/api/session'

export { sonnerToast as toast }

/**
 * Copies text to the clipboard and reports the outcome with a toast. Failures are logged
 * so a denied clipboard permission can be diagnosed from the console.
 * @param text - Value to place on the clipboard.
 * @param label - Name in the success toast, e.g. "ARN" shows "ARN copied".
 */
export async function copyText(text: string, label: string) {
  try {
    await navigator.clipboard.writeText(text)
    sonnerToast.success(`${label} copied`)
  } catch (err) {
    console.error('copyText failed:', err)
    sonnerToast.error('Failed to copy')
  }
}

export function toastApiError(
  err: unknown,
  fallback: string,
  options?: Parameters<typeof sonnerToast.error>[1],
) {
  if (isSessionExpiredError(err)) return
  const message = err instanceof Error ? err.message : fallback
  sonnerToast.error(message || fallback, options)
}
