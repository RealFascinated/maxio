<script lang="ts">
  import { tick, untrack } from 'svelte'
  import { createMutation, createQuery } from '@tanstack/svelte-query'
  import { createVirtualizer, defaultRangeExtractor } from '@tanstack/svelte-virtual'
  import { createColumnHelper, createTable } from '@tanstack/svelte-table'
  import * as Table from '$lib/components/ui/table'
  import { sortableHeader, sortableTableFeatures } from '$lib/table/sortable'
  import {
    VIRTUAL_ROW_HEIGHT,
    bodyOffsetInScroll,
    focusLeftTable,
    replacementRowIndex,
    scrollContainerOf,
    virtualPadding,
    windowWithFocusedRow,
  } from '$lib/table/virtual-rows'
  import type { Bucket } from '$lib/api/buckets'
  import { Button } from '$lib/components/ui/button'
  import { Callout } from '$lib/components/ui/callout'
  import { Badge } from '$lib/components/ui/badge'
  import { ConfirmDialog } from '$lib/components/ui/confirm-dialog'
  import { DataTableHeader } from '$lib/components/ui/data-table'
  import { Dialog } from '$lib/components/ui/dialog'
  import * as DropdownMenu from '$lib/components/ui/dropdown-menu'
  import { EmptyState } from '$lib/components/ui/empty-state'
  import { Input } from '$lib/components/ui/input'
  import { Label } from '$lib/components/ui/label'
  import { PageHeader } from '$lib/components/ui/page-header'
  import { Skeleton } from '$lib/components/ui/skeleton'
  import { Toolbar } from '$lib/components/ui/toolbar'
  import MoreHorizontal from 'lucide-svelte/icons/ellipsis'
  import Plus from 'lucide-svelte/icons/plus'
  import Trash2 from 'lucide-svelte/icons/trash-2'
  import Settings from 'lucide-svelte/icons/settings'
  import { toast, toastApiError } from '$lib/toast'
  import { bucketKeys } from '$lib/api/keys'
  import { createBucket as createBucketApi, deleteBucket as deleteBucketApi, listBuckets } from '$lib/api/buckets'
  import { ApiError } from '$lib/api/http'
  import { queryClient } from '$lib/query/client'
  import { goto } from '$app/navigation'
  import { page } from '$app/state'
  import { formatBytes } from '$lib/format-bytes'
  import { formatDate } from '$lib/format'
  import { routes } from '$lib/navigation'

  interface Props {
    canCreateBucket?: boolean
  }
  let { canCreateBucket = true }: Props = $props()

  let showCreate = $state(false)
  let newBucketName = $state('')
  let bucketToDelete = $state<string | null>(null)
  let createBucketInput = $state<HTMLInputElement | null>(null)
  let searchInput = $state('')
  let filterInputElement = $state<HTMLInputElement | null>(null)
  let tableBody = $state<HTMLTableSectionElement | null>(null)
  let viewportWidth = $state(0)
  let menuOpen = $state(false)
  let menuBucket = $state<Bucket | null>(null)
  let menuAnchor = $state({ top: 0, left: 0, width: 0, height: 0 })
  /** The row button that opened the shared menu; focus returns to it on close. */
  let menuReturnFocus: HTMLElement | null = null

  $effect(() => {
    if (showCreate && createBucketInput) {
      setTimeout(() => createBucketInput?.focus(), 0)
    }
  })

  $effect(() => {
    if (!page.url.searchParams.has('new')) return
    if (canCreateBucket) showCreate = true
    goto(routes.home(), { replace: true, reset: false })
  })

  const bucketNameRules = [
    { valid: (name: string) => name.length >= 3 && name.length <= 63, message: 'Must be 3–63 characters' },
    { valid: (name: string) => /^[a-z0-9.-]+$/.test(name), message: 'Lowercase letters, digits, hyphens and dots only' },
    { valid: (name: string) => /^[a-z0-9]/.test(name) && /[a-z0-9]$/.test(name), message: 'Must start and end with a letter or digit' },
    { valid: (name: string) => !name.includes('..'), message: 'Must not contain consecutive dots' },
    { valid: (name: string) => !/^\d{1,3}(\.\d{1,3}){3}$/.test(name), message: 'Must not be formatted as an IP address' },
  ]

  const createNameError = $derived.by(() => {
    const name = newBucketName.trim()
    if (!name) return null
    return bucketNameRules.find((rule) => !rule.valid(name))?.message ?? null
  })

  const bucketsQuery = createQuery(() => ({
    queryKey: bucketKeys.list(),
    queryFn: listBuckets,
  }))

  const allBuckets = $derived(bucketsQuery.data?.buckets ?? [])
  const filteredBuckets = $derived.by(() => {
    const q = searchInput.trim().toLowerCase()
    if (!q) return allBuckets
    return allBuckets.filter((bucket) => bucket.name.toLowerCase().includes(q))
  })

  function savedBytes(bucket: Bucket): number | undefined {
    if (bucket.sizeBytes === null || bucket.storedBytes === null) return undefined
    return Math.max(0, bucket.sizeBytes - bucket.storedBytes)
  }

  const columnHelper = createColumnHelper<typeof sortableTableFeatures, Bucket>()
  const columns = [
    columnHelper.accessor('name', { header: sortableHeader('Name') }),
    columnHelper.accessor((bucket) => bucket.objectCount ?? undefined, {
      id: 'objectCount',
      header: sortableHeader('Objects'),
      sortUndefined: 'last',
    }),
    columnHelper.accessor((bucket) => bucket.sizeBytes ?? undefined, {
      id: 'sizeBytes',
      header: sortableHeader('Size'),
      sortUndefined: 'last',
    }),
    columnHelper.accessor((bucket) => bucket.storedBytes ?? undefined, {
      id: 'storedBytes',
      header: sortableHeader('On disk'),
      sortUndefined: 'last',
    }),
    columnHelper.accessor(savedBytes, {
      id: 'savedBytes',
      header: sortableHeader('Saved'),
      sortUndefined: 'last',
    }),
    columnHelper.accessor('createdAt', { header: sortableHeader('Created') }),
    columnHelper.accessor('publicRead', { header: sortableHeader('Access') }),
    columnHelper.display({ id: 'actions', enableSorting: false, header: '' }),
  ]

  const table = createTable({
    features: sortableTableFeatures,
    columns: columns as never,
    getRowId: (bucket) => bucket.name,
    get data() {
      return filteredBuckets
    },
  })

  /** Buckets in the order they are shown, after the client-side sort. Row indexes refer to this list. */
  const shownBuckets = $derived(table.getRowModel().rows.map((row) => row.original))

  /**
   * Name of the bucket that holds keyboard focus. Kept rendered after it scrolls out of the window,
   * so focus is not dropped to the body. Plain state: read by the range extractor, not for rendering.
   */
  let focusedBucketName: string | null = null
  /** Index the focused bucket had when it was last in the list; its replacement takes this position. */
  let focusedRowLastIndex = 0

  /** Only rows near the viewport are rendered; the rest are spacer rows. Keyed by bucket name. */
  const virtualizer = createVirtualizer<HTMLElement, HTMLElement>({
    count: 0,
    getScrollElement: () => (tableBody ? scrollContainerOf(tableBody) : null),
    estimateSize: () => VIRTUAL_ROW_HEIGHT,
    overscan: 12,
    getItemKey: (index) => table.getRowModel().rows[index]?.id ?? index,
    rangeExtractor: (range) => {
      const focusedIndex =
        focusedBucketName === null ? null : shownBuckets.findIndex((bucket) => bucket.name === focusedBucketName)
      return windowWithFocusedRow(defaultRangeExtractor(range), focusedIndex, range.count)
    },
  })

  // A new key function on every change of rows: the virtualizer only drops its cached keys when it changes.
  $effect(() => {
    const body = tableBody
    const rows = table.getRowModel().rows
    viewportWidth
    if (!body) return
    const scroll = scrollContainerOf(body)
    if (!scroll) return
    const scrollMargin = bodyOffsetInScroll(body, scroll)
    untrack(() =>
      $virtualizer.setOptions({
        count: rows.length,
        scrollMargin,
        getItemKey: (index) => rows[index]?.id ?? index,
      }),
    )
  })

  $effect(() => {
    const body = tableBody
    if (!body) return
    const trackFocus = (event: FocusEvent) => {
      const row = (event.target as HTMLElement).closest('tr[aria-rowindex]')
      const index = row ? Number(row.getAttribute('aria-rowindex')) - 2 : -1
      focusedBucketName = shownBuckets[index]?.name ?? null
      focusedRowLastIndex = Math.max(index, 0)
    }
    const clearFocus = (event: FocusEvent) => {
      if (!event.relatedTarget) focusedBucketName = null
    }
    // Focus that leaves the table (the filter, page content) ends the row's focus; the row stays
    // remembered only while focus is in a dialog or menu it opened.
    const forgetFocusOutside = (event: FocusEvent) => {
      if (focusLeftTable(event, body)) focusedBucketName = null
    }
    body.addEventListener('focusin', trackFocus)
    body.addEventListener('focusout', clearFocus)
    document.addEventListener('focusin', forgetFocusOutside)
    document.addEventListener('focusout', forgetFocusOutside)
    return () => {
      body.removeEventListener('focusin', trackFocus)
      body.removeEventListener('focusout', clearFocus)
      document.removeEventListener('focusin', forgetFocusOutside)
      document.removeEventListener('focusout', forgetFocusOutside)
    }
  })

  /**
   * Moves focus from a removed focused bucket to the bucket now in its place, or to the filter input when
   * none is left. Called only once focus has fallen back to the body.
   */
  function focusReplacementBucket(buckets: Bucket[]) {
    const replacementIndex = replacementRowIndex(focusedRowLastIndex, buckets.length)
    if (replacementIndex === null) {
      focusedBucketName = null
      filterInputElement?.focus()
      return
    }
    focusedBucketName = buckets[replacementIndex]!.name
    focusedRowLastIndex = replacementIndex
    untrack(() => $virtualizer.scrollToIndex(replacementIndex))
    tick().then(() =>
      tableBody
        ?.querySelector<HTMLElement>(`tr[aria-rowindex="${replacementIndex + 2}"] button[aria-label^="Actions for"]`)
        ?.focus(),
    )
  }

  // A focused bucket that left the list hands focus on once focus has fallen back to the body. While
  // focus sits elsewhere (the filter input, or a confirm dialog that still holds focus) it is only remembered.
  $effect(() => {
    const buckets = shownBuckets
    if (focusedBucketName === null) return
    const index = buckets.findIndex((bucket) => bucket.name === focusedBucketName)
    if (index !== -1) {
      focusedRowLastIndex = index
      return
    }
    if (document.activeElement === document.body) focusReplacementBucket(buckets)
  })

  // The shared menu is anchored to a fixed point, so it would drift from its row on scroll.
  $effect(() => {
    const scroll = tableBody ? scrollContainerOf(tableBody) : null
    if (!scroll) return
    const closeMenu = () => (menuOpen = false)
    scroll.addEventListener('scroll', closeMenu, { passive: true })
    return () => scroll.removeEventListener('scroll', closeMenu)
  })

  // A resize moves the row under the fixed-position menu, so the menu closes rather than drifting.
  $effect(() => {
    viewportWidth
    menuOpen = false
  })

  /**
   * Header classes per column. The table is laid out with fixed widths so that virtual rows
   * cannot resize columns while scrolling; the name column takes the remaining width.
   */
  const columnClasses: Record<string, string> = {
    objectCount: 'w-30 text-right',
    sizeBytes: 'w-32 text-right',
    storedBytes: 'w-32 text-right',
    savedBytes: 'w-26 text-right',
    createdAt: 'w-68',
    publicRead: 'w-28',
    actions: 'w-10 sticky right-0 border-l border-border',
  }

  const createBucketMutation = createMutation(() => ({
    mutationFn: createBucketApi,
    onSuccess: (_data, name) => {
      toast.success(`Bucket ${name} created`)
      newBucketName = ''
      showCreate = false
      queryClient.invalidateQueries({ queryKey: bucketKeys.list() })
    },
  }))

  const deleteBucketMutation = createMutation(() => ({
    mutationFn: deleteBucketApi,
    onSuccess: (_data, name) => {
      toast.success(`Bucket ${name} deleted`)
      queryClient.invalidateQueries({ queryKey: bucketKeys.list() })
    },
  }))

  function closeCreate() {
    showCreate = false
    newBucketName = ''
  }

  function openRowMenu(bucket: Bucket, button: HTMLElement) {
    const rect = button.getBoundingClientRect()
    menuAnchor = { top: rect.top, left: rect.left, width: rect.width, height: rect.height }
    menuReturnFocus = button
    menuBucket = bucket
    menuOpen = true
  }

  async function createBucket() {
    const name = newBucketName.trim()
    if (!name || createNameError) return
    try {
      await createBucketMutation.mutateAsync(name)
    } catch (err) {
      console.error('createBucket failed:', err)
      toastApiError(err, 'Connection failed')
    }
  }

  async function confirmDeleteBucket() {
    if (!bucketToDelete) return
    const name = bucketToDelete
    // Removing the row drops its focus, which forgets the row, so this is read before the delete starts.
    const focusWasOnBucket = focusedBucketName === name
    try {
      await deleteBucketMutation.mutateAsync(name)
      bucketToDelete = null
      // The dialog gives focus back only as it closes, which can be after the removed row has gone.
      requestAnimationFrame(() =>
        requestAnimationFrame(() => {
          if (focusWasOnBucket && document.activeElement === document.body) focusReplacementBucket(shownBuckets)
        }),
      )
    } catch (err) {
      console.error('deleteBucket failed:', err)
      toastApiError(err, 'Connection failed')
    }
  }
</script>

<svelte:window bind:innerWidth={viewportWidth} />

<div class="flex flex-col gap-3">
  <PageHeader title="Buckets" />

  {#if bucketsQuery.isError}
    <Callout type="danger">
      {bucketsQuery.error instanceof ApiError ? bucketsQuery.error.message : 'Failed to load buckets'}
    </Callout>
  {:else if !bucketsQuery.isPending && allBuckets.length === 0}
    <div class="rounded-surface border border-border bg-panel">
      <EmptyState title="No buckets">
        {#snippet action()}
          {#if canCreateBucket}
            <Button size="sm" onclick={() => (showCreate = true)}><Plus />Create bucket</Button>
          {/if}
        {/snippet}
      </EmptyState>
    </div>
  {:else}
    <Toolbar>
      <Input
        placeholder="Filter"
        class="w-56 max-w-full"
        bind:value={searchInput}
        bind:ref={filterInputElement}
        aria-label="Filter buckets"
      />
      {#snippet end()}
        {#if !bucketsQuery.isPending}
          <span class="num text-xs text-muted-foreground">
            {filteredBuckets.length === allBuckets.length
              ? allBuckets.length
              : `${filteredBuckets.length} of ${allBuckets.length}`}
            {allBuckets.length === 1 ? 'bucket' : 'buckets'}
          </span>
        {/if}
        {#if canCreateBucket}
          <Button size="md" onclick={() => (showCreate = true)}><Plus />Create bucket</Button>
        {/if}
      {/snippet}
    </Toolbar>

    {#if !bucketsQuery.isPending && filteredBuckets.length === 0}
      <div class="rounded-surface border border-border bg-panel">
        <EmptyState title="No matching buckets" />
      </div>
    {:else}
      <!--
        Fixed column widths sum to 904px; the name column needs 160px more, so the table scrolls sideways
        below 1064px. The row menu column is sticky so it stays in view without scrolling.
      -->
      <Table.Root class="table-fixed min-w-[1064px]" aria-rowcount={filteredBuckets.length + 1}>
        <DataTableHeader {table} headClass={(columnId) => columnClasses[columnId]} rowClass="hover:bg-transparent" />
        <Table.Body bind:ref={tableBody}>
          {#if bucketsQuery.isPending}
            {#each Array(5) as _, index (index)}
              <Table.Row class="hover:bg-transparent">
                <Table.Cell><Skeleton class="w-40" /></Table.Cell>
                <Table.Cell><Skeleton class="ml-auto w-12" /></Table.Cell>
                <Table.Cell><Skeleton class="ml-auto w-16" /></Table.Cell>
                <Table.Cell><Skeleton class="ml-auto w-16" /></Table.Cell>
                <Table.Cell><Skeleton class="ml-auto w-20" /></Table.Cell>
                <Table.Cell><Skeleton class="w-32" /></Table.Cell>
                <Table.Cell></Table.Cell>
                <Table.Cell></Table.Cell>
              </Table.Row>
            {/each}
          {:else}
            {const rows = $derived(table.getRowModel().rows)}
            {const items = $derived($virtualizer.getVirtualItems().filter((item) => item.index < rows.length))}
            {const padding = $derived(virtualPadding(items, $virtualizer.getTotalSize(), $virtualizer.options.scrollMargin))}
            {#if padding.top > 0}
              <tr aria-hidden="true"><td colspan={columns.length} class="p-0" style:height="{padding.top}px"></td></tr>
            {/if}
            {#each items as item (item.key)}
              {const bucket = $derived(rows[item.index]!.original)}
              {const saved = $derived(savedBytes(bucket))}
              <Table.Row class="group cursor-pointer" aria-rowindex={item.index + 2} onclick={() => goto(routes.bucket(bucket.name))}>
                <Table.Cell class="truncate font-medium">
                  <a
                    href={routes.bucket(bucket.name)}
                    class="rounded-control hover:underline"
                    onclick={(e: Event) => e.stopPropagation()}
                  >{bucket.name}</a>
                </Table.Cell>
                <Table.Cell class="num text-right text-muted-foreground">
                  {bucket.objectCount !== null ? bucket.objectCount.toLocaleString() : '—'}
                </Table.Cell>
                <Table.Cell class="num text-right text-muted-foreground">
                  {bucket.sizeBytes !== null ? formatBytes(bucket.sizeBytes) : '—'}
                </Table.Cell>
                <Table.Cell class="num text-right text-muted-foreground">
                  {bucket.storedBytes !== null ? formatBytes(bucket.storedBytes) : '—'}
                </Table.Cell>
                <Table.Cell class="num text-right text-muted-foreground">
                  {#if saved}
                    {formatBytes(saved)} ({Math.round((saved / bucket.sizeBytes!) * 100)}%)
                  {:else}
                    —
                  {/if}
                </Table.Cell>
                <Table.Cell class="num text-muted-foreground">{formatDate(bucket.createdAt)}</Table.Cell>
                <Table.Cell>
                  {#if bucket.publicRead}
                    <Badge variant="warning" label="Public" />
                  {/if}
                </Table.Cell>
                <Table.Cell class="sticky right-0 w-10 border-l border-border bg-panel pr-2 pl-0 text-right group-hover:bg-hover">
                  {#if bucket.canManageSettings || bucket.canDelete}
                    <Button
                      variant="ghost"
                      size="icon-xs"
                      aria-label="Actions for {bucket.name}"
                      aria-haspopup="menu"
                      aria-expanded={menuOpen && menuBucket?.name === bucket.name}
                      onclick={(event: MouseEvent) => {
                        event.stopPropagation()
                        openRowMenu(bucket, event.currentTarget as HTMLElement)
                      }}
                    ><MoreHorizontal /></Button>
                  {/if}
                </Table.Cell>
              </Table.Row>
            {/each}
            {#if padding.bottom > 0}
              <tr aria-hidden="true"><td colspan={columns.length} class="p-0" style:height="{padding.bottom}px"></td></tr>
            {/if}
          {/if}
        </Table.Body>
      </Table.Root>

      <DropdownMenu.Root bind:open={menuOpen}>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <span
              {...props}
              class="pointer-events-none fixed"
              style:top="{menuAnchor.top}px"
              style:left="{menuAnchor.left}px"
              style:width="{menuAnchor.width}px"
              style:height="{menuAnchor.height}px"
              aria-hidden="true"
            ></span>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content
          align="end"
          onCloseAutoFocus={(event: Event) => {
            event.preventDefault()
            menuReturnFocus?.focus()
          }}
        >
          {#if menuBucket}
            {const bucket = $derived(menuBucket)}
            {#if bucket.canManageSettings}
              <DropdownMenu.Item onSelect={() => goto(routes.bucketSettings(bucket.name))}>
                <Settings />Settings
              </DropdownMenu.Item>
            {/if}
            {#if bucket.canManageSettings && bucket.canDelete}
              <DropdownMenu.Separator />
            {/if}
            {#if bucket.canDelete}
              <DropdownMenu.Item variant="destructive" onSelect={() => (bucketToDelete = bucket.name)}>
                <Trash2 />Delete
              </DropdownMenu.Item>
            {/if}
          {/if}
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    {/if}
  {/if}
</div>

<Dialog
  open={showCreate}
  title="Create bucket"
  loading={createBucketMutation.isPending}
  onClose={closeCreate}
>
  <form
    id="create-bucket-form"
    onsubmit={(e) => { e.preventDefault(); createBucket() }}
    class="flex flex-col gap-1.5"
  >
    <Label for="bucket-name">Name</Label>
    <Input
      bind:ref={createBucketInput}
      id="bucket-name"
      type="text"
      bind:value={newBucketName}
      placeholder="bucket-name"
      autocomplete="off"
      disabled={createBucketMutation.isPending}
      aria-invalid={createNameError ? true : undefined}
      aria-describedby={createNameError ? 'bucket-name-error' : undefined}
    />
    {#if createNameError}
      <p id="bucket-name-error" class="text-xs text-danger">{createNameError}</p>
    {/if}
  </form>
  {#snippet footer()}
    <Button type="button" variant="secondary" disabled={createBucketMutation.isPending} onclick={closeCreate}>
      Cancel
    </Button>
    <Button
      type="submit"
      form="create-bucket-form"
      loading={createBucketMutation.isPending}
      disabled={!newBucketName.trim() || createNameError !== null}
    >
      Create
    </Button>
  {/snippet}
</Dialog>

<ConfirmDialog
  open={bucketToDelete !== null}
  title="Delete bucket"
  confirmLabel="Delete"
  confirmVariant="destructive"
  confirmationText={bucketToDelete ?? undefined}
  loading={deleteBucketMutation.isPending}
  onClose={() => (bucketToDelete = null)}
  onConfirm={confirmDeleteBucket}
/>
