<script lang="ts" generics="TData extends RowData">
  import { FlexRender, type RowData, type Table as TableInstance } from '@tanstack/svelte-table'
  import * as Table from '$lib/components/ui/table'
  import type { sortableTableFeatures } from '$lib/table/sortable'

  /**
   * Renders the header rows of a TanStack table with the shared table head markup.
   * `headClass` adds per-column classes and `rowClass` styles the header row; both are optional.
   */
  interface Props {
    table: TableInstance<typeof sortableTableFeatures, TData>
    headClass?: (columnId: string) => string | undefined
    rowClass?: string
  }

  let { table, headClass, rowClass }: Props = $props()
</script>

<Table.Header>
  {#each table.getHeaderGroups() as headerGroup (headerGroup.id)}
    <Table.Row class={rowClass}>
      {#each headerGroup.headers as header (header.id)}
        <Table.Head class={headClass?.(header.column.id)}>
          {#if !header.isPlaceholder}
            <FlexRender header={header} />
          {/if}
        </Table.Head>
      {/each}
    </Table.Row>
  {/each}
</Table.Header>
