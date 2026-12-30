<script lang="ts">
  import { createQuery } from '@tanstack/svelte-query'
  import PolicyBuilder from './PolicyBuilder.svelte'
  import PolicyJsonPanel from './PolicyJsonPanel.svelte'
  import { Button } from '$lib/components/ui/button'
  import { SegmentedControl } from '$lib/components/ui/segmented-control'
  import { listBuckets } from '$lib/api/buckets'
  import { bucketKeys } from '$lib/api/keys'
  import { parsePolicyDocument, prettyPolicyJson, serializePolicyDocument } from '$lib/policy/document'
  import { defaultBucketPolicy, defaultIdentityPolicy } from '$lib/policy/defaults'
  import type { PolicyDocument, PolicyEditorMode, PolicyVariant } from '$lib/policy/types'
  import { validatePolicyDocument, validatePolicyText, isPolicyValid, blockingPolicyIssue } from '$lib/policy/validation'
  import { toast } from '$lib/toast'

  interface Props {
    variant?: PolicyVariant
    value?: string
    readonly?: boolean
    /** Bucket context for bucket-policy validation (e.g. current bucket in settings). */
    buckets?: string[]
    onchange?: (value: string) => void
  }

  let {
    variant = 'identity',
    value = $bindable(''),
    readonly = false,
    buckets = [],
    onchange,
  }: Props = $props()

  const bucketsQuery = createQuery(() => ({
    queryKey: bucketKeys.list(),
    queryFn: listBuckets,
  }))

  const accessibleBuckets = $derived([
    ...new Set([...buckets, ...(bucketsQuery.data?.buckets.map((bucket) => bucket.name) ?? [])]),
  ])

  const contextBucket = $derived(buckets[0])

  let mode = $state<PolicyEditorMode>('builder')
  let document = $state<PolicyDocument | null>(null)
  let jsonText = $state('')
  let jsonIssues = $state<ReturnType<typeof validatePolicyText>['issues']>([])
  let lastSyncedValue = $state('')

  function defaultForVariant(): string {
    if (variant === 'bucket' && contextBucket) {
      return defaultBucketPolicy(contextBucket)
    }
    return defaultIdentityPolicy()
  }

  function syncFromValue(text: string) {
    const trimmed = text.trim()
    const source = trimmed || defaultForVariant()
    const parsed = parsePolicyDocument(source)
    document = parsed
    jsonText = serializePolicyDocument(parsed, true)
    jsonIssues = validatePolicyDocument(parsed, variant, contextBucket)
  }

  $effect(() => {
    if (value === lastSyncedValue) return
    lastSyncedValue = value
    syncFromValue(value)
  })

  /** Writes the compact form back to `value` and notifies the parent; `onchange` fires last. */
  function publish(doc: PolicyDocument) {
    lastSyncedValue = value = serializePolicyDocument(doc)
    onchange?.(value)
  }

  function emitDocument(doc: PolicyDocument) {
    document = doc
    jsonText = serializePolicyDocument(doc, true)
    jsonIssues = validatePolicyDocument(doc, variant, contextBucket)
    publish(doc)
  }

  function formatJson() {
    const pretty = prettyPolicyJson(jsonText)
    if (!pretty) {
      toast.error('Policy document must be valid JSON')
      return
    }
    onJsonChange(pretty)
  }

  function switchMode(next: PolicyEditorMode) {
    if (next === mode) return
    if (next === 'builder') {
      const result = validatePolicyText(jsonText, variant, contextBucket)
      if (!isPolicyValid(result)) {
        jsonIssues = result.issues
        toast.error(blockingPolicyIssue(result.issues, 'Invalid policy JSON'))
        return
      }
      document = result.doc
      publish(result.doc)
    } else if (document) {
      jsonText = serializePolicyDocument(document, true)
      jsonIssues = validatePolicyDocument(document, variant, contextBucket)
    }
    mode = next
  }

  function onJsonChange(text: string) {
    jsonText = text
    const result = validatePolicyText(text, variant, contextBucket)
    jsonIssues = result.issues
    if (result.doc && isPolicyValid(result)) {
      publish(result.doc)
    }
  }
</script>

<div class="flex flex-col gap-3">
  {#if !readonly}
    <div class="flex items-center justify-between gap-2">
      <SegmentedControl
        aria-label="Policy editor mode"
        value={mode}
        options={[
          { value: 'builder', label: 'Builder' },
          { value: 'json', label: 'JSON' },
        ]}
        onValueChange={(next) => switchMode(next as PolicyEditorMode)}
      />
      {#if mode === 'json'}
        <Button type="button" variant="secondary" size="sm" onclick={formatJson}>Format</Button>
      {/if}
    </div>
  {/if}

  {#if mode === 'builder' && document}
    <PolicyBuilder
      bind:document
      {variant}
      {accessibleBuckets}
      {contextBucket}
      bucketsLoading={bucketsQuery.isPending}
      {readonly}
      onchange={emitDocument}
    />
  {:else}
    <PolicyJsonPanel bind:value={jsonText} {readonly} issues={jsonIssues} onchange={onJsonChange} />
  {/if}
</div>
