<script lang="ts">
  import Plus from 'lucide-svelte/icons/plus'
  import { Button } from '$lib/components/ui/button'
  import { newStatement } from '$lib/policy/document'
  import type { PolicyDocument, PolicyVariant } from '$lib/policy/types'
  import PolicyStatementCard from './PolicyStatementCard.svelte'

  interface Props {
    document: PolicyDocument
    variant: PolicyVariant
    accessibleBuckets?: string[]
    contextBucket?: string
    bucketsLoading?: boolean
    readonly?: boolean
    onchange?: (document: PolicyDocument) => void
  }

  let { document = $bindable(), variant, accessibleBuckets = [], contextBucket, bucketsLoading = false, readonly = false, onchange }: Props = $props()

  function addStatement() {
    document = {
      ...document,
      Statement: [...document.Statement, newStatement(variant, contextBucket)],
    }
    onchange?.(document)
  }

  function updateStatement(index: number, stmt: (typeof document.Statement)[0]) {
    const statements = [...document.Statement]
    statements[index] = stmt
    document = { ...document, Statement: statements }
    onchange?.(document)
  }

  function deleteStatement(index: number) {
    document = {
      ...document,
      Statement: document.Statement.filter((_, i) => i !== index),
    }
    onchange?.(document)
  }

  function moveStatement(index: number, direction: -1 | 1) {
    const next = index + direction
    if (next < 0 || next >= document.Statement.length) return
    const statements = [...document.Statement]
    const tmp = statements[index]
    statements[index] = statements[next]
    statements[next] = tmp
    document = { ...document, Statement: statements }
    onchange?.(document)
  }
</script>

<div class="flex flex-col gap-3">
  {#each document.Statement as stmt, i (i)}
    <PolicyStatementCard
      bind:statement={document.Statement[i]}
      index={i}
      total={document.Statement.length}
      {variant}
      {accessibleBuckets}
      {bucketsLoading}
      {readonly}
      onchange={(s) => updateStatement(i, s)}
      ondelete={() => deleteStatement(i)}
      onmove={(dir) => moveStatement(i, dir)}
    />
  {/each}

  {#if !readonly}
    <Button type="button" variant="secondary" size="sm" class="self-start" onclick={addStatement}>
      <Plus />Add statement
    </Button>
  {/if}
</div>
