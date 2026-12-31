<script lang="ts">
  import { goto } from '$app/navigation'
  import { tick, untrack } from 'svelte'
  import { createInfiniteQuery, createMutation, createQuery, type InfiniteData } from '@tanstack/svelte-query'
  import { createVirtualizer, defaultRangeExtractor } from '@tanstack/svelte-virtual'
  import {
    createColumnHelper,
    createTable,
    FlexRender,
    type SortingState,
  } from '@tanstack/svelte-table'
  import * as Table from '$lib/components/ui/table'
  import { dedupeByKey } from '$lib/table/dedupe-by-key'
  import { serverSortableTableFeatures, sortableHeader } from '$lib/table/sortable'
  import {
    VIRTUAL_ROW_HEIGHT,
    bodyOffsetInScroll,
    focusLeftTable,
    gapBefore,
    replacementRowIndex,
    scrollContainerOf,
    virtualPadding,
    windowWithFocusedRow,
  } from '$lib/table/virtual-rows'
  import type { ObjectListSort, ObjectsResponse } from '$lib/api/objects'
  import { Button } from '$lib/components/ui/button'
  import { Callout } from '$lib/components/ui/callout'
  import { ConfirmDialog } from '$lib/components/ui/confirm-dialog'
  import { Dialog } from '$lib/components/ui/dialog'
  import * as DropdownMenu from '$lib/components/ui/dropdown-menu'
  import { EmptyState } from '$lib/components/ui/empty-state'
  import { Input } from '$lib/components/ui/input'
  import { Label } from '$lib/components/ui/label'
  import { ProgressBar } from '$lib/components/ui/progress-bar'
  import { SegmentedControl } from '$lib/components/ui/segmented-control'
  import { Skeleton } from '$lib/components/ui/skeleton'
  import { Toolbar } from '$lib/components/ui/toolbar'
  import * as Tooltip from '$lib/components/ui/tooltip'
  import Folder from 'lucide-svelte/icons/folder'
  import FileIcon from 'lucide-svelte/icons/file'
  import ImageIcon from 'lucide-svelte/icons/image'
  import FileText from 'lucide-svelte/icons/file-text'
  import FileCode from 'lucide-svelte/icons/file-code'
  import FileArchive from 'lucide-svelte/icons/file-archive'
  import FileSpreadsheet from 'lucide-svelte/icons/file-spreadsheet'
  import Music from 'lucide-svelte/icons/music'
  import Video from 'lucide-svelte/icons/video'
  import ArrowUp from 'lucide-svelte/icons/arrow-up'
  import Copy from 'lucide-svelte/icons/copy'
  import Download from 'lucide-svelte/icons/download'
  import Upload from 'lucide-svelte/icons/upload'
  import Trash2 from 'lucide-svelte/icons/trash-2'
  import Share2 from 'lucide-svelte/icons/share-2'
  import Check from 'lucide-svelte/icons/check'
  import Minus from 'lucide-svelte/icons/minus'
  import FolderPlus from 'lucide-svelte/icons/folder-plus'
  import Info from 'lucide-svelte/icons/info'
  import Eye from 'lucide-svelte/icons/eye'
  import MoreHorizontal from 'lucide-svelte/icons/more-horizontal'
  import Search from 'lucide-svelte/icons/search'
  import X from 'lucide-svelte/icons/x'
  import ObjectDetailDrawer from './ObjectDetailDrawer.svelte'
  import FilePreview from './FilePreview.svelte'
  import { formatBytes } from '$lib/format-bytes'
  import { formatDate } from '$lib/format'
  import { isPreviewable } from '$lib/preview'
  import { copyText, toast, toastApiError } from '$lib/toast'
  import { bucketKeys, objectKeys, settingsKeys } from '$lib/api/keys'
  import { createFolder as createFolderApi, deleteFolder as deleteFolderApi, deleteFolders as deleteFoldersApi, deleteObject as deleteObjectApi, deleteObjects as deleteObjectsApi, downloadUrl, listObjects, previewFolderDelete, presignObject, uploadObject, type FolderDeletePreview, type S3File } from '$lib/api/objects'
  import { getVersioning } from '$lib/api/settings'
  import { ApiError } from '$lib/api/http'
  import { queryClient } from '$lib/query/client'
  import { cn, displayName } from '$lib/utils'
  import { bucketObjectsUrl } from '$lib/navigation'
  import { register } from '$lib/shortcuts'

  interface Props {
    bucket: string
    prefix?: string
  }
  let { bucket, prefix = '' }: Props = $props()
  let searchInput = $state('')
  let searchInputElement = $state<HTMLInputElement | null>(null)
  let searchQuery = $state('')
  let fileInput: HTMLInputElement | undefined = $state()
  let shareKey = $state<string | null>(null)
  let shareExpires = $state(3600)
  let shareUrl = $state('')
  let shareLoading = $state(false)
  /** Lets only the newest presign request update the share URL or clear loading; older replies are ignored. */
  let latestShareRequestId = 0
  type UploadItem = { id: number; name: string; abort?: AbortController; loaded: number; total: number; status: 'queued' | 'uploading' | 'done' | 'error' | 'cancelled' }
  let uploads = $state<UploadItem[]>([])
  let uploadSeq = 0
  let showCreateFolder = $state(false)
  let newFolderName = $state('')
  let detailFile = $state<S3File | null>(null)
  let previewFile = $state<S3File | null>(null)
  let pendingDelete = $state<string | null>(null)
  let pendingDeletePrefix = $state<string | null>(null)
  let showBulkDeleteConfirm = $state(false)
  let folderDeletePreview = $state<FolderDeletePreview | null>(null)
  let folderDeletePreviewLoading = $state(false)
  let selectedKeys = $state<Set<string>>(new Set())
  let createFolderInput = $state<HTMLInputElement | null>(null)
  let sentinelEl = $state<HTMLDivElement | undefined>()
  let dragDepth = $state(0)
  let sorting = $state<SortingState>([])
  let wide = $state(false)
  let tableBody = $state<HTMLTableSectionElement | null>(null)
  let viewportWidth = $state(0)
  let menuOpen = $state(false)
  type ListRow = { kind: 'folder'; key: string } | { kind: 'file'; key: string; file: S3File }
  let menuRow = $state<ListRow | null>(null)
  let menuAnchor = $state({ top: 0, left: 0, width: 0, height: 0 })
  /** The row button that opened the shared menu; focus returns to it on close. */
  let menuReturnFocus: HTMLElement | null = null
  const isDragging = $derived(dragDepth > 0)

  const listSort = $derived<ObjectListSort>(
    (sorting[0]?.id as ObjectListSort | undefined) ?? 'name',
  )
  const listOrder = $derived(sorting[0]?.desc ? 'desc' : 'asc')

  $effect(() => {
    const query = window.matchMedia('(min-width: 1024px)')
    wide = query.matches
    const update = (event: MediaQueryListEvent) => (wide = event.matches)
    query.addEventListener('change', update)
    return () => query.removeEventListener('change', update)
  })

  $effect(() => {
    const unregisterUpload = register('u', () => fileInput?.click(), {
      description: 'Upload files',
      group: 'Objects',
    })
    const unregisterFolder = register('n', () => (showCreateFolder = true), {
      description: 'New folder',
      group: 'Objects',
    })
    return () => {
      unregisterUpload()
      unregisterFolder()
    }
  })

  $effect(() => {
    if (showCreateFolder && createFolderInput) {
      queueMicrotask(() => createFolderInput?.focus())
    }
  })

  $effect(() => {
    prefix
    clearSearch()
    sorting = []
    detailFile = null
    previewFile = null
    shareKey = null
  })

  $effect(() => {
    const value = searchInput
    const id = setTimeout(() => {
      searchQuery = value.trim()
    }, 300)
    return () => clearTimeout(id)
  })

  const objectsQuery = createInfiniteQuery(() => ({
    queryKey: objectKeys.list(bucket, prefix, searchQuery || undefined, listSort, listOrder),
    queryFn: ({ pageParam }) =>
      listObjects(bucket, prefix, pageParam, searchQuery || undefined, listSort, listOrder),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (lastPage) => lastPage.nextContinuationToken ?? undefined,
  }))

  /** Loads the next page on scroll. A failed page waits for Retry instead of re-fetching on every scroll. */
  function maybeFetchNextPage() {
    if (
      objectsQuery.hasNextPage &&
      !objectsQuery.isFetchingNextPage &&
      !objectsQuery.isFetchNextPageError &&
      !objectsQuery.isPending
    ) {
      objectsQuery.fetchNextPage()
    }
  }

  $effect(() => {
    const el = sentinelEl
    if (!el) return

    const observer = new IntersectionObserver((entries) => {
      if (entries[0]?.isIntersecting) {
        maybeFetchNextPage()
      }
    })
    observer.observe(el)
    return () => observer.disconnect()
  })

  const versioningQuery = createQuery(() => ({
    queryKey: settingsKeys.versioning(bucket),
    queryFn: () => getVersioning(bucket),
  }))

  const uploadMutation = createMutation(() => ({
    mutationFn: async (items: { item: UploadItem; file: File }[]) => {
      let uploaded = 0
      let failed = 0
      for (const { item, file } of items) {
        if (item.status === 'cancelled') continue
        item.status = 'uploading'
        item.abort = new AbortController()
        try {
          await uploadObject(bucket, `${prefix}${file.name}`, file, (loaded, total) => {
            item.loaded = loaded
            item.total = total
          }, item.abort.signal)
        } catch (err) {
          if (err instanceof DOMException && err.name === 'AbortError') {
            item.status = 'cancelled'
            continue
          }
          // A failed file must not leave the rest of the queue stuck in "Queued".
          console.error('uploadObject failed:', err)
          item.status = 'error'
          failed++
          continue
        }
        item.loaded = item.total
        item.status = 'done'
        uploaded++
      }
      return { uploaded, failed }
    },
    onSuccess: ({ uploaded, failed }) => {
      if (uploaded > 0) toast.success(uploaded === 1 ? 'File uploaded' : `${uploaded} files uploaded`)
      if (failed > 0) toast.error(failed === 1 ? 'Upload failed' : `${failed} uploads failed`)
      if (fileInput) fileInput.value = ''
      queryClient.invalidateQueries({ queryKey: objectKeys.listScope(bucket, prefix) })
      queryClient.invalidateQueries({ queryKey: bucketKeys.list() })
    },
  }))

  type ObjectListCache = InfiniteData<ObjectsResponse, string | undefined>

  /**
   * Drops deleted objects and folders from every cached listing of this folder. Patching the
   * pages in place avoids refetching all of them after each delete. Fetches already running would
   * land with the deleted rows, so they are cancelled first and restarted afterwards.
   */
  async function removeFromObjectCache(removedKeys: string[], removedFolders: string[]) {
    const scopeKey = objectKeys.listScope(bucket, prefix)
    const wasFetching = queryClient.isFetching({ queryKey: scopeKey }) > 0
    await queryClient.cancelQueries({ queryKey: scopeKey })
    const removed = new Set(removedKeys)
    queryClient.setQueriesData<ObjectListCache>(
      { queryKey: scopeKey },
      (data) =>
        data && {
          ...data,
          pages: data.pages.map((page) => ({
            ...page,
            files: page.files.filter(
              (file) =>
                !removed.has(file.key) && !removedFolders.some((folder) => file.key.startsWith(folder)),
            ),
            prefixes: page.prefixes.filter((folder) => !removedFolders.includes(folder)),
          })),
        },
    )
    // Cancelling reverted the listing to its pages from before the fetch, so load them again.
    if (wasFetching) {
      queryClient.invalidateQueries({ queryKey: scopeKey, refetchType: 'active' })
    }
  }

  /** Refetches the loaded pages after a delete whose outcome is unknown. */
  function refetchObjectListing() {
    queryClient.invalidateQueries({ queryKey: objectKeys.listScope(bucket, prefix) })
  }

  /**
   * Marks the listings of every parent folder stale without refetching them now. Deleting the
   * last object in a folder removes that folder from its parent's listing, so the cached parent
   * would still show it; it refetches when the user navigates back.
   */
  function markParentListingsStale() {
    if (!prefix) return
    let ancestor = upPrefix
    for (;;) {
      queryClient.invalidateQueries({ queryKey: objectKeys.listScope(bucket, ancestor), refetchType: 'none' })
      if (!ancestor) return
      ancestor = ancestor.replace(/[^/]+\/$/, '')
    }
  }

  const deleteObjectMutation = createMutation(() => ({
    mutationFn: (key: string) => deleteObjectApi(bucket, key),
    onSuccess: async (_data, key) => {
      toast.success(`"${displayName(key)}" deleted`)
      selectedKeys = new Set([...selectedKeys].filter((k) => k !== key))
      if (detailFile?.key === key) detailFile = null
      await removeFromObjectCache([key], [])
      markParentListingsStale()
      queryClient.invalidateQueries({ queryKey: bucketKeys.list() })
    },
    onError: refetchObjectListing,
  }))

  const deleteSelectionMutation = createMutation(() => ({
    mutationFn: async ({ folders, objects }: { folders: string[]; objects: string[] }) => {
      const [objectResult, folderResult] = await Promise.all([
        objects.length > 0 ? deleteObjectsApi(bucket, objects) : Promise.resolve({ deleted: 0, failed: [] as string[] }),
        deleteFoldersApi(bucket, folders),
      ])
      return { objectResult, folderResult }
    },
    onSuccess: async ({ objectResult, folderResult }, { folders, objects }) => {
      const foldersOk = folders.length - folderResult.failed.length
      const objectsOk = objects.length - objectResult.failed.length
      const failed = [...objectResult.failed, ...folderResult.failed]

      if (foldersOk > 0 || objectsOk > 0) {
        const parts: string[] = []
        if (foldersOk > 0) parts.push(foldersOk === 1 ? '1 folder' : `${foldersOk} folders`)
        if (objectsOk > 0) parts.push(objectsOk === 1 ? '1 object' : `${objectsOk} objects`)
        let msg = `${parts.join(' and ')} deleted`
        if (foldersOk > 0 && folderResult.deleted > 0) {
          msg += ` (${folderResult.deleted} object${folderResult.deleted === 1 ? '' : 's'} inside)`
        }
        toast.success(msg)
      }
      if (failed.length > 0) {
        toast.error(
          failed.length === 1
            ? `Failed to delete "${displayName(failed[0])}"`
            : `Failed to delete ${failed.length} items`,
        )
      }
      const failedKeys = new Set(failed)
      await removeFromObjectCache(
        objects.filter((key) => !failedKeys.has(key)),
        folders.filter((folder) => !failedKeys.has(folder)),
      )
      markParentListingsStale()
      queryClient.invalidateQueries({ queryKey: bucketKeys.list() })
      selectedKeys = failedKeys
      showBulkDeleteConfirm = false
    },
    onError: refetchObjectListing,
  }))

  const createFolderMutation = createMutation(() => ({
    mutationFn: (name: string) => createFolderApi(bucket, `${prefix}${name}`),
    onSuccess: (_data, name) => {
      toast.success(`Folder "${name}" created`)
      newFolderName = ''
      showCreateFolder = false
      queryClient.invalidateQueries({ queryKey: objectKeys.listScope(bucket, prefix) })
    },
  }))

  const deleteFolderMutation = createMutation(() => ({
    mutationFn: (folderPrefix: string) => deleteFolderApi(bucket, folderPrefix),
    onSuccess: async (result, folderPrefix) => {
      const label = prefixLabel(folderPrefix)
      toast.success(
        result.deleted === 0
          ? `Folder "${label}" deleted`
          : `Folder "${label}" deleted (${result.deleted} object${result.deleted === 1 ? '' : 's'})`,
      )
      pendingDeletePrefix = null
      selectedKeys = new Set([...selectedKeys].filter((k) => k !== folderPrefix))
      await removeFromObjectCache([], [folderPrefix])
      markParentListingsStale()
      queryClient.invalidateQueries({ queryKey: bucketKeys.list() })
    },
    onError: refetchObjectListing,
  }))

  const files = $derived(
    dedupeByKey(
      objectsQuery.data?.pages.flatMap((page) => page.files) ?? [],
      (file) => file.key,
    ),
  )
  const fileKeys = $derived(files.map((file) => file.key))
  const prefixes = $derived.by(() => {
    const seen = new Set<string>()
    const result: string[] = []
    for (const page of objectsQuery.data?.pages ?? []) {
      for (const p of page.prefixes) {
        if (p === prefix) continue
        const folder = `${prefix}${p.slice(prefix.length).split('/')[0]}/`
        if (!seen.has(folder)) {
          seen.add(folder)
          result.push(folder)
        }
      }
    }
    return result
  })
  const selectableKeys = $derived([...prefixes, ...fileKeys])
  const selectedCount = $derived(selectedKeys.size)
  const selectedFolderPrefixes = $derived(prefixes.filter((p) => selectedKeys.has(p)))
  const selectedFiles = $derived(files.filter((file) => selectedKeys.has(file.key)))
  const allSelected = $derived(selectableKeys.length > 0 && selectableKeys.every((key) => selectedKeys.has(key)))
  const someSelected = $derived(selectableKeys.some((key) => selectedKeys.has(key)))

  type ObjectRow = { id: string }

  const objectColumnHelper = createColumnHelper<typeof serverSortableTableFeatures, ObjectRow>()
  const objectColumns = [
    objectColumnHelper.display({ id: 'select', enableSorting: false, header: '' }),
    objectColumnHelper.accessor('id', { id: 'name', header: sortableHeader('Name') }),
    objectColumnHelper.accessor('id', { id: 'size', header: sortableHeader('Size') }),
    objectColumnHelper.accessor('id', { id: 'modified', header: sortableHeader('Modified') }),
    objectColumnHelper.accessor('id', { id: 'type', header: sortableHeader('Type') }),
    objectColumnHelper.display({ id: 'actions', enableSorting: false, header: '' }),
  ]

  const objectTable = createTable({
    features: serverSortableTableFeatures,
    columns: objectColumns as never,
    data: [],
    state: {
      get sorting() {
        return sorting
      },
    },
    onSortingChange: (updater) => {
      sorting = typeof updater === 'function' ? updater(sorting) : updater
    },
  })

  const listRows = $derived<ListRow[]>([
    ...prefixes.map((folder): ListRow => ({ kind: 'folder', key: folder })),
    ...files.map((file): ListRow => ({ kind: 'file', key: file.key, file })),
  ])

  /**
   * Key of the row that holds keyboard focus. The virtualizer always renders it, even after it
   * scrolls out of the window, so focus is not dropped to the body. Keyed rather than indexed, so a
   * refetch, filter or sort that moves the row keeps its focus. Plain state: it is read by the range
   * extractor on each scroll, not used to drive rendering.
   */
  let focusedRowKey: string | null = null
  /** Index the focused row had when it was last in the list; its replacement takes this position. */
  let focusedRowLastIndex = 0

  /** Only rows near the viewport are rendered; the rest are spacer rows. */
  const virtualizer = createVirtualizer<HTMLElement, HTMLElement>({
    count: 0,
    getScrollElement: () => (tableBody ? scrollContainerOf(tableBody) : null),
    estimateSize: () => VIRTUAL_ROW_HEIGHT,
    overscan: 12,
    getItemKey: (index) => listRows[index]?.key ?? index,
    rangeExtractor: (range) => {
      const focusedIndex = focusedRowKey === null ? null : listRows.findIndex((row) => row.key === focusedRowKey)
      return windowWithFocusedRow(defaultRangeExtractor(range), focusedIndex, range.count)
    },
  })

  // A new key function on every change of rows: the virtualizer only drops its cached keys when it changes.
  $effect(() => {
    const body = tableBody
    const rows = listRows
    viewportWidth
    if (!body) return
    const scroll = scrollContainerOf(body)
    if (!scroll) return
    const scrollMargin = bodyOffsetInScroll(body, scroll)
    untrack(() =>
      $virtualizer.setOptions({
        count: rows.length,
        scrollMargin,
        getItemKey: (index) => rows[index]?.key ?? index,
      }),
    )
  })

  // Fetches only once the rendered window reaches the last loaded row. Before the first page
  // has rows, the window is empty, so this does not fire until the list can actually be scrolled.
  $effect(() => {
    const lastRenderedIndex = $virtualizer.getVirtualItems().at(-1)?.index
    if (lastRenderedIndex !== undefined && lastRenderedIndex >= listRows.length - 1) {
      maybeFetchNextPage()
    }
  })

  $effect(() => {
    const body = tableBody
    if (!body) return
    const trackFocus = (event: FocusEvent) => {
      const row = (event.target as HTMLElement).closest('tr[aria-rowindex]')
      const index = row ? Number(row.getAttribute('aria-rowindex')) - 2 : -1
      focusedRowKey = listRows[index]?.key ?? null
      focusedRowLastIndex = Math.max(index, 0)
    }
    const clearFocus = (event: FocusEvent) => {
      if (!event.relatedTarget) focusedRowKey = null
    }
    // Focus that leaves the table (the filter, page content) ends the row's focus; the row stays
    // remembered only while focus is in a dialog or menu it opened.
    const forgetFocusOutside = (event: FocusEvent) => {
      if (focusLeftTable(event, body)) focusedRowKey = null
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
   * Moves focus from a removed focused row to the row now in its place, or to the search input when no
   * rows are left. Called only once focus has fallen back to the body.
   */
  function focusReplacementRow(rows: ListRow[]) {
    const replacementIndex = replacementRowIndex(focusedRowLastIndex, rows.length)
    if (replacementIndex === null) {
      focusedRowKey = null
      searchInputElement?.focus()
      return
    }
    focusedRowKey = rows[replacementIndex]!.key
    focusedRowLastIndex = replacementIndex
    untrack(() => $virtualizer.scrollToIndex(replacementIndex))
    tick().then(() =>
      tableBody
        ?.querySelector<HTMLElement>(`tr[aria-rowindex="${replacementIndex + 2}"] button[aria-label^="Actions for"]`)
        ?.focus(),
    )
  }

  // A focused row that left the list (deleted, filtered or sorted away) hands focus on once focus has
  // fallen back to the body. While focus sits elsewhere (the search input, or a confirm dialog that
  // still holds focus) the row is only remembered, so the delete flow can settle focus afterwards.
  $effect(() => {
    const rows = listRows
    if (focusedRowKey === null) return
    const index = rows.findIndex((row) => row.key === focusedRowKey)
    if (index !== -1) {
      focusedRowLastIndex = index
      return
    }
    if (document.activeElement === document.body) focusReplacementRow(rows)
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

  /** Index the open menu's row had when the menu opened; a different index means it moved. */
  let menuRowIndex = -1

  // A refetch can move the row under the fixed-position menu, or remove it.
  $effect(() => {
    const row = menuRow
    listRows
    if (!menuOpen || !row) return
    const currentIndex = listRows.findIndex((candidate) => candidate.key === row.key)
    if (currentIndex !== menuRowIndex) menuOpen = false
  })

  function openRowMenu(row: ListRow, button: HTMLElement) {
    const rect = button.getBoundingClientRect()
    menuAnchor = { top: rect.top, left: rect.left, width: rect.width, height: rect.height }
    menuReturnFocus = button
    menuRow = row
    menuRowIndex = listRows.findIndex((candidate) => candidate.key === row.key)
    menuOpen = true
  }

  $effect(() => {
    prefix
    searchQuery
    listSort
    listOrder
    selectedKeys = new Set()
  })

  $effect(() => {
    const folderPrefixes = pendingDeletePrefix
      ? [pendingDeletePrefix]
      : showBulkDeleteConfirm
        ? selectedFolderPrefixes
        : []

    if (folderPrefixes.length === 0) {
      folderDeletePreview = null
      folderDeletePreviewLoading = false
      return
    }

    let cancelled = false
    folderDeletePreview = null
    folderDeletePreviewLoading = true

    previewFolderDelete(bucket, folderPrefixes)
      .then((preview) => {
        if (!cancelled) folderDeletePreview = preview
      })
      .catch((err) => {
        console.error('previewFolderDelete failed:', err)
      })
      .finally(() => {
        if (!cancelled) folderDeletePreviewLoading = false
      })

    return () => {
      cancelled = true
    }
  })

  const versioningEnabled = $derived(!!versioningQuery.data?.enabled)

  const expiryOptions = [
    { value: '3600', label: '1 hour' },
    { value: '21600', label: '6 hours' },
    { value: '86400', label: '24 hours' },
    { value: '604800', label: '7 days' },
  ]

  const skeletonRows = [0, 1, 2, 3, 4, 5, 6, 7]

  const upPrefix = $derived(prefix.replace(/[^/]+\/$/, ''))
  const showType = $derived(!(detailFile && wide))

  /**
   * Header classes per column. With a fixed table layout the column widths come from the header
   * row, so the name header must claim the remaining width itself or it collapses on narrow
   * viewports while the other columns keep their fixed widths.
   */
  function columnClass(id: string): string | undefined {
    switch (id) {
      case 'select':
        return 'w-9 p-0'
      case 'name':
        return 'w-full'
      case 'size':
        return 'w-24 text-right'
      case 'modified':
        return 'hidden w-44 sm:table-cell'
      case 'type':
        return 'hidden w-40 md:table-cell'
      case 'actions':
        return 'w-9 p-0 pr-1'
    }
  }

  function clearSearch() {
    searchInput = ''
    searchQuery = ''
  }

  function navigateTo(newPrefix: string) {
    goto(bucketObjectsUrl(bucket, newPrefix))
  }

  function objectLabel(key: string): string {
    if (searchQuery && prefix && key.startsWith(prefix)) {
      return key.slice(prefix.length)
    }
    return displayName(key)
  }

  function prefixLabel(folderPrefix: string): string {
    return folderPrefix.slice(prefix.length).replace(/\/$/, '')
  }

  function fileIconFor(contentType: string, key: string) {
    const type = contentType.split(';')[0].trim().toLowerCase()
    const ext = key.slice(key.lastIndexOf('.') + 1).toLowerCase()
    if (type.startsWith('image/')) return ImageIcon
    if (type.startsWith('audio/')) return Music
    if (type.startsWith('video/')) return Video
    if (['zip', 'tar', 'gz', 'tgz', '7z', 'rar', 'bz2', 'xz'].includes(ext) || /zip|tar|compressed/.test(type)) return FileArchive
    if (['csv', 'xls', 'xlsx', 'tsv'].includes(ext) || /spreadsheet|excel|csv/.test(type)) return FileSpreadsheet
    if (type.includes('json') || type.includes('xml') || type.includes('javascript') || ['js', 'ts', 'json', 'xml', 'yaml', 'yml', 'toml', 'html', 'css', 'rs', 'py', 'sh', 'svelte'].includes(ext)) return FileCode
    if (type.startsWith('text/') || type === 'application/pdf' || ['txt', 'md', 'pdf', 'doc', 'docx', 'log'].includes(ext)) return FileText
    return FileIcon
  }

  function cancelUpload(item: UploadItem) {
    if (item.status === 'queued') item.status = 'cancelled'
    else if (item.status === 'uploading') item.abort?.abort()
  }

  function uploadPercent(item: UploadItem): number {
    if (item.total > 0) return Math.round((item.loaded / item.total) * 100)
    return item.status === 'done' ? 100 : 0
  }

  function dragHasFiles(event: DragEvent): boolean {
    return event.dataTransfer?.types.includes('Files') ?? false
  }

  function onDragEnter(event: DragEvent) {
    if (!dragHasFiles(event) || uploadMutation.isPending) return
    event.preventDefault()
    dragDepth++
  }

  function onDragLeave(event: DragEvent) {
    if (!dragHasFiles(event)) return
    event.preventDefault()
    dragDepth = Math.max(0, dragDepth - 1)
  }

  function onDragOver(event: DragEvent) {
    if (!dragHasFiles(event) || uploadMutation.isPending) return
    event.preventDefault()
    if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy'
  }

  function onDrop(event: DragEvent) {
    event.preventDefault()
    dragDepth = 0
    if (uploadMutation.isPending) return
    const dropped = event.dataTransfer?.files
    if (dropped?.length) void uploadFiles(dropped)
  }

  async function uploadFiles(files: FileList | File[]) {
    const fileArray = Array.from(files)
    if (fileArray.length === 0) return

    uploads = fileArray.map((file) => ({ id: uploadSeq++, name: file.name, loaded: 0, total: file.size, status: 'queued' }))
    try {
      await uploadMutation.mutateAsync(fileArray.map((file, index) => ({ item: uploads[index], file })))
    } catch (err) {
      console.error('Upload failed:', err)
      toastApiError(err, 'Upload failed')
      if (fileInput) fileInput.value = ''
    }
  }

  /**
   * Hands focus on from a row removed by a confirmed delete, when the row held focus at confirm time. The
   * confirm dialog gives focus back only as it closes, which can be after the removed row has gone, so this
   * waits two frames before checking.
   */
  function settleFocusAfterDelete(focusWasOnRow: boolean) {
    requestAnimationFrame(() =>
      requestAnimationFrame(() => {
        if (focusWasOnRow && document.activeElement === document.body) focusReplacementRow(listRows)
      }),
    )
  }

  async function confirmPendingDelete() {
    if (!pendingDelete) return
    const key = pendingDelete
    // Removing the row drops its focus, which forgets the row, so this is read before the delete starts.
    const focusWasOnRow = focusedRowKey === key
    try {
      await deleteObjectMutation.mutateAsync(key)
      pendingDelete = null
      settleFocusAfterDelete(focusWasOnRow)
    } catch (err) {
      console.error('deleteObject failed:', err)
      toastApiError(err, 'Failed to connect to server')
    }
  }

  async function confirmPendingFolderDelete() {
    if (!pendingDeletePrefix) return
    const folderPrefix = pendingDeletePrefix
    const focusWasOnRow = focusedRowKey === folderPrefix
    try {
      await deleteFolderMutation.mutateAsync(folderPrefix)
      settleFocusAfterDelete(focusWasOnRow)
    } catch (err) {
      console.error('deleteFolder failed:', err)
      toastApiError(err, 'Failed to delete folder')
    }
  }

  function toggleSelect(key: string) {
    const next = new Set(selectedKeys)
    if (next.has(key)) next.delete(key)
    else next.add(key)
    selectedKeys = next
  }

  function toggleSelectAll() {
    if (allSelected) {
      selectedKeys = new Set()
      return
    }
    selectedKeys = new Set(selectableKeys)
  }

  function requestBulkDelete() {
    if (selectedCount === 0) return
    showBulkDeleteConfirm = true
  }

  function deleteStatsSuffix(extraCount = 0, extraSizeBytes = 0): string {
    if (folderDeletePreviewLoading) return ' Counting objects…'
    if (!folderDeletePreview && extraCount === 0) return ''
    const count = (folderDeletePreview?.count ?? 0) + extraCount
    const sizeBytes = (folderDeletePreview?.sizeBytes ?? 0) + extraSizeBytes
    const objects = count === 1 ? '1 object' : `${count.toLocaleString()} objects`
    return ` This will delete ${objects} (${formatBytes(sizeBytes)}).`
  }

  function bulkDeleteDescription(): string {
    const folders = selectedFolderPrefixes.length
    const objects = selectedFiles.length
    if (folders > 0 && objects > 0) {
      return `This will permanently delete ${folders === 1 ? '1 folder' : `${folders} folders`} (and everything inside ${folders === 1 ? 'it' : 'them'}) and ${objects === 1 ? '1 object' : `${objects} objects`}.${deleteStatsSuffix(objects, selectedFiles.reduce((sum, file) => sum + file.size, 0))}`
    }
    if (folders === 1) {
      return singleFolderDeleteDescription(selectedFolderPrefixes[0])
    }
    if (folders > 0) {
      return `This will permanently delete ${folders} folders and everything inside them.${deleteStatsSuffix()}`
    }
    if (objects === 1) {
      return `This will delete "${displayName([...selectedKeys].find((k) => fileKeys.includes(k))!)}" from this bucket.`
    }
    return `This will permanently delete ${objects} objects from this bucket.`
  }

  function singleFolderDeleteDescription(folderPrefix: string): string {
    return `This will permanently delete the folder "${prefixLabel(folderPrefix)}" and everything inside it.${deleteStatsSuffix()}`
  }

  function bulkDeleteLabel(): string {
    const folders = selectedFolderPrefixes.length
    const objects = selectedFiles.length
    if (folders > 0 && objects > 0) {
      return `Delete ${selectedCount} items`
    }
    if (folders > 0) {
      return folders === 1 ? 'Delete folder' : `Delete ${folders} folders`
    }
    return objects === 1 ? 'Delete object' : `Delete ${objects} objects`
  }

  async function confirmBulkDelete() {
    if (selectedCount === 0) return
    try {
      await deleteSelectionMutation.mutateAsync({
        folders: selectedFolderPrefixes,
        objects: selectedFiles.map((file) => file.key),
      })
    } catch (err) {
      console.error('deleteSelection failed:', err)
      toastApiError(err, 'Failed to delete selection')
    }
  }

  async function generateShareUrl() {
    if (!shareKey) return
    const key = shareKey
    const expires = shareExpires
    const requestId = ++latestShareRequestId
    shareLoading = true
    try {
      const data = await presignObject(bucket, key, expires)
      if (requestId === latestShareRequestId && shareKey === key && shareExpires === expires) shareUrl = data.url
    } catch (err) {
      console.error('shareObject failed:', err)
      toastApiError(err, 'Failed to generate share link')
    } finally {
      if (requestId === latestShareRequestId) shareLoading = false
    }
  }

  function openShare(key: string) {
    shareUrl = ''
    shareExpires = 3600
    shareKey = key
    void generateShareUrl()
  }

  function selectShareExpiry(value: string) {
    shareExpires = Number(value)
    shareUrl = ''
    void generateShareUrl()
  }

  async function createFolder() {
    const name = newFolderName.trim()
    if (!name) return
    try {
      await createFolderMutation.mutateAsync(name)
    } catch (err) {
      console.error('createFolder failed:', err)
      toastApiError(err, 'Failed to create folder')
    }
  }

  function closeCreateFolder() {
    showCreateFolder = false
    newFolderName = ''
  }

  /** Row clicks open the row unless the click landed on an interactive child. */
  function isRowClick(event: MouseEvent): boolean {
    return !(event.target as HTMLElement).closest('a, button, label, input')
  }
</script>

{#snippet checkbox(checked: boolean, indeterminate: boolean, label: string, onchange: () => void)}
  <label class="flex h-8 w-9 cursor-pointer items-center justify-center">
    <input
      type="checkbox"
      class="peer sr-only"
      {checked}
      {indeterminate}
      aria-label={label}
      {onchange}
    />
    <span
      class="flex size-4 items-center justify-center rounded-control border border-border-strong bg-inset text-accent-foreground transition-colors peer-checked:border-accent peer-checked:bg-accent peer-indeterminate:border-accent peer-indeterminate:bg-accent peer-focus-visible:outline-2 peer-focus-visible:outline-offset-2 peer-focus-visible:outline-accent"
    >
      {#if checked}
        <Check class="size-3" strokeWidth={3} />
      {:else if indeterminate}
        <Minus class="size-3" strokeWidth={3} />
      {/if}
    </span>
  </label>
{/snippet}

<svelte:window bind:innerWidth={viewportWidth} />

{#snippet detailDrawer(file: S3File, panel: boolean)}
  <ObjectDetailDrawer
    {panel}
    {bucket}
    {file}
    {versioningEnabled}
    onClose={() => (detailFile = null)}
    onPreview={(previewed) => (previewFile = previewed)}
    onShare={openShare}
    onDelete={(key) => (pendingDelete = key)}
    onVersionDeleted={() => queryClient.invalidateQueries({ queryKey: objectKeys.listScope(bucket, prefix) })}
  />
{/snippet}

<div
  class="flex items-start gap-3"
  role="region"
  aria-label="Object browser drop zone"
  ondragenter={onDragEnter}
  ondragleave={onDragLeave}
  ondragover={onDragOver}
  ondrop={onDrop}
>
  <div class="relative flex min-h-[calc(100dvh-11rem)] min-w-0 flex-1 flex-col gap-3">
    {#if isDragging}
      <div
        class="pointer-events-none absolute inset-0 z-10 flex items-center justify-center rounded-surface border border-dashed border-accent bg-background/80 text-sm font-medium"
        aria-hidden="true"
      >
        Drop files to upload
      </div>
    {/if}

    <input
      bind:this={fileInput}
      type="file"
      multiple
      class="hidden"
      onchange={() => fileInput?.files && void uploadFiles(fileInput.files)}
    />

    <Toolbar>
      {#if selectedCount > 0}
        <span class="num text-sm font-medium">{selectedCount} selected</span>
        <Button
          variant="destructive"
          onclick={requestBulkDelete}
          disabled={deleteSelectionMutation.isPending}
        >
          <Trash2 /> Delete
        </Button>
        <Button variant="ghost" onclick={() => (selectedKeys = new Set())}>Clear</Button>
      {:else}
        {#if prefix}
          <Tooltip.Root>
            <Tooltip.Trigger>
              {#snippet child({ props })}
                <Button
                  {...props}
                  variant="outline"
                  size="icon"
                  href={bucketObjectsUrl(bucket, upPrefix)}
                  aria-label="Parent folder"
                >
                  <ArrowUp />
                </Button>
              {/snippet}
            </Tooltip.Trigger>
            <Tooltip.Content>Parent folder</Tooltip.Content>
          </Tooltip.Root>
        {/if}
        <div class="relative min-w-32 max-w-xs flex-1">
          <Search class="pointer-events-none absolute left-2 top-1/2 size-3.5 -translate-y-1/2 text-subtle" />
          <Input
            type="text"
            placeholder="Search in folder"
            class="pl-7 pr-7"
            bind:value={searchInput}
            bind:ref={searchInputElement}
            aria-label="Search objects"
          />
          {#if searchInput}
            <Button
              variant="ghost"
              size="icon-xs"
              class="absolute right-0.5 top-1/2 -translate-y-1/2"
              onclick={clearSearch}
              aria-label="Clear search"
            >
              <X />
            </Button>
          {/if}
        </div>
      {/if}
      {#snippet end()}
        {#if selectedCount === 0 && !objectsQuery.isPending}
          <span class="num hidden text-sm text-muted-foreground sm:inline">
            {(files.length + prefixes.length).toLocaleString()}{objectsQuery.hasNextPage ? '+' : ''} items
          </span>
        {/if}
        <Button variant="secondary" aria-label="New folder" onclick={() => (showCreateFolder = true)}>
          <FolderPlus /> <span class="hidden sm:inline">New folder</span>
        </Button>
        <Button
          aria-label="Upload"
          loading={uploadMutation.isPending}
          onclick={() => fileInput?.click()}
        >
          {#if !uploadMutation.isPending}<Upload />{/if} <span class="hidden sm:inline">Upload</span>
        </Button>
      {/snippet}
    </Toolbar>

    {#if objectsQuery.isError && !objectsQuery.isFetchNextPageError}
      <Callout type="danger">{objectsQuery.error instanceof ApiError ? objectsQuery.error.message : 'Failed to load objects'}</Callout>
    {/if}
    {#if objectsQuery.isFetchNextPageError}
      <Callout type="danger">
        <div class="flex items-center justify-between gap-3">
          <span>Couldn't load more objects.</span>
          <Button size="sm" variant="outline" onclick={() => objectsQuery.fetchNextPage()}>Retry</Button>
        </div>
      </Callout>
    {/if}

    {#if !objectsQuery.isPending && files.length === 0 && prefixes.length === 0 && !objectsQuery.isError}
      <div class="rounded-surface border border-border bg-panel">
        <EmptyState title={searchQuery ? `No objects matching "${searchQuery}"` : 'No objects'}>
          {#snippet action()}
            {#if !searchQuery}
              <Button onclick={() => fileInput?.click()}><Upload /> Upload</Button>
            {/if}
          {/snippet}
        </EmptyState>
      </div>
    {:else}
      <!-- Fixed columns sum to 168px; the name column keeps at least 160px, so the table scrolls sideways below 328px. -->
      <Table.Root class="table-fixed min-w-[328px]" aria-rowcount={objectsQuery.hasNextPage ? -1 : listRows.length + 1}>
        <Table.Header>
          {#each objectTable.getHeaderGroups() as headerGroup (headerGroup.id)}
            <Table.Row>
              {#each headerGroup.headers as header (header.id)}
                {#if header.column.id !== 'type' || showType}
                  <Table.Head class={columnClass(header.column.id)}>
                    {#if header.column.id === 'select'}
                      {#if selectableKeys.length > 0}
                        {@render checkbox(allSelected, !allSelected && someSelected, allSelected ? 'Deselect all' : 'Select all', toggleSelectAll)}
                      {/if}
                    {:else if !header.isPlaceholder}
                      <FlexRender header={header} />
                    {/if}
                  </Table.Head>
                {/if}
              {/each}
            </Table.Row>
          {/each}
        </Table.Header>
        <Table.Body bind:ref={tableBody}>
          {#if objectsQuery.isPending}
            {#each skeletonRows as index (index)}
              <Table.Row>
                <Table.Cell class="w-9 p-0"></Table.Cell>
                <Table.Cell><Skeleton class="w-48 max-w-full" /></Table.Cell>
                <Table.Cell><Skeleton class="ml-auto w-12" /></Table.Cell>
                <Table.Cell class="hidden sm:table-cell"><Skeleton class="w-32" /></Table.Cell>
                {#if showType}<Table.Cell class="hidden md:table-cell"><Skeleton class="w-24" /></Table.Cell>{/if}
                <Table.Cell class="w-9 p-0"></Table.Cell>
              </Table.Row>
            {/each}
          {:else}
            {const items = $derived($virtualizer.getVirtualItems().filter((item) => item.index < listRows.length))}
            {const padding = $derived(virtualPadding(items, $virtualizer.getTotalSize(), $virtualizer.options.scrollMargin))}
            {#each items as item, position (item.key)}
              {const gap = $derived(gapBefore(item, items[position - 1], $virtualizer.options.scrollMargin))}
              {#if gap > 0}
                <tr aria-hidden="true"><td colspan={showType ? 6 : 5} class="p-0" style:height="{gap}px"></td></tr>
              {/if}
              {const row = $derived(listRows[item.index]!)}
              {#if row.kind === 'folder'}
                {const p = $derived(row.key)}
                <Table.Row
                  class="cursor-pointer"
                  aria-rowindex={item.index + 2}
                  data-state={selectedKeys.has(p) ? 'selected' : undefined}
                  onclick={(e) => {
                    if (isRowClick(e)) navigateTo(p)
                  }}
                >
                  <Table.Cell class="w-9 p-0">
                    {@render checkbox(selectedKeys.has(p), false, `Select ${prefixLabel(p)}`, () => toggleSelect(p))}
                  </Table.Cell>
                  <Table.Cell class="w-full max-w-0">
                    <a href={bucketObjectsUrl(bucket, p)} class="flex min-w-0 items-center gap-2 rounded-control font-medium hover:underline">
                      <Folder class="size-4 shrink-0 text-muted-foreground" />
                      <span class="truncate">{prefixLabel(p)}/</span>
                    </a>
                  </Table.Cell>
                  <Table.Cell></Table.Cell>
                  <Table.Cell class="hidden sm:table-cell"></Table.Cell>
                  {#if showType}<Table.Cell class="hidden text-muted-foreground md:table-cell">Folder</Table.Cell>{/if}
                  <Table.Cell class="w-9 p-0 pr-1">
                    <Button
                      variant="ghost"
                      size="icon-xs"
                      aria-label={`Actions for ${prefixLabel(p)}`}
                      aria-haspopup="menu"
                      aria-expanded={menuOpen && menuRow?.key === p}
                      onclick={(event: MouseEvent) => openRowMenu(row, event.currentTarget as HTMLElement)}
                    >
                      <MoreHorizontal />
                    </Button>
                  </Table.Cell>
                </Table.Row>
              {:else}
                {const file = $derived(row.file)}
                {const RowIcon = $derived(fileIconFor(file.contentType, file.key))}
                <Table.Row
                  class="cursor-pointer"
                  aria-rowindex={item.index + 2}
                  data-state={selectedKeys.has(file.key) || detailFile?.key === file.key ? 'selected' : undefined}
                  onclick={(e) => {
                    if (isRowClick(e)) detailFile = file
                  }}
                >
                  <Table.Cell class="w-9 p-0">
                    {@render checkbox(selectedKeys.has(file.key), false, `Select ${objectLabel(file.key)}`, () => toggleSelect(file.key))}
                  </Table.Cell>
                  <Table.Cell class="w-full max-w-0">
                    <button
                      type="button"
                      class="flex w-full min-w-0 items-center gap-2 rounded-control text-left font-medium hover:underline"
                      onclick={() => (detailFile = file)}
                    >
                      <RowIcon class="size-4 shrink-0 text-muted-foreground" />
                      <span class="truncate">{objectLabel(file.key)}</span>
                    </button>
                  </Table.Cell>
                  <Table.Cell class="num text-right text-muted-foreground">{formatBytes(file.size)}</Table.Cell>
                  <Table.Cell class="num hidden text-muted-foreground sm:table-cell">{formatDate(file.lastModified)}</Table.Cell>
                  {#if showType}
                    <Table.Cell class="hidden max-w-40 truncate text-muted-foreground md:table-cell">{file.contentType || '—'}</Table.Cell>
                  {/if}
                  <Table.Cell class="w-9 p-0 pr-1">
                    <Button
                      variant="ghost"
                      size="icon-xs"
                      aria-label={`Actions for ${objectLabel(file.key)}`}
                      aria-haspopup="menu"
                      aria-expanded={menuOpen && menuRow?.key === file.key}
                      onclick={(event: MouseEvent) => openRowMenu(row, event.currentTarget as HTMLElement)}
                    >
                      <MoreHorizontal />
                    </Button>
                  </Table.Cell>
                </Table.Row>
              {/if}
            {/each}
            {#if padding.bottom > 0}
              <tr aria-hidden="true"><td colspan={showType ? 6 : 5} class="p-0" style:height="{padding.bottom}px"></td></tr>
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
          onCloseAutoFocus={(event: Event) => {
            event.preventDefault()
            menuReturnFocus?.focus()
          }}
        >
          {#if menuRow}
            {const row = $derived(menuRow)}
            {#if row.kind === 'folder'}
              {const folderPrefix = $derived(row.key)}
              <DropdownMenu.Item variant="destructive" onSelect={() => (pendingDeletePrefix = folderPrefix)}>
                <Trash2 /> Delete folder
              </DropdownMenu.Item>
            {:else}
              {const file = $derived(row.file)}
              <DropdownMenu.Item onSelect={() => (detailFile = file)}>
                <Info /> Details
              </DropdownMenu.Item>
              {#if isPreviewable(file.contentType, file.key)}
                <DropdownMenu.Item onSelect={() => (previewFile = file)}>
                  <Eye /> Preview
                </DropdownMenu.Item>
              {/if}
              <DropdownMenu.Item onSelect={() => openShare(file.key)}>
                <Share2 /> Copy presigned URL
              </DropdownMenu.Item>
              <DropdownMenu.Item>
                {#snippet child({ props })}
                  <a {...props} href={downloadUrl(bucket, file.key)}><Download /> Download</a>
                {/snippet}
              </DropdownMenu.Item>
              <DropdownMenu.Separator />
              <DropdownMenu.Item variant="destructive" onSelect={() => (pendingDelete = file.key)}>
                <Trash2 /> Delete
              </DropdownMenu.Item>
            {/if}
          {/if}
        </DropdownMenu.Content>
      </DropdownMenu.Root>
      <div bind:this={sentinelEl} class="h-px" aria-hidden="true"></div>
      {#if objectsQuery.isFetchingNextPage}
        <div class="flex justify-center py-1"><Skeleton class="w-24" /></div>
      {/if}
    {/if}
  </div>

  {#if detailFile && wide}
    {@render detailDrawer(detailFile, true)}
  {/if}
</div>

{#if detailFile && !wide}
  {@render detailDrawer(detailFile, false)}
{/if}

<Dialog
  open={showCreateFolder}
  title="New folder"
  loading={createFolderMutation.isPending}
  onClose={closeCreateFolder}
>
  <form id="create-folder-form" onsubmit={(e) => { e.preventDefault(); createFolder() }} class="flex flex-col gap-1.5">
    <Label for="folder-name">Name</Label>
    <Input
      bind:ref={createFolderInput}
      id="folder-name"
      type="text"
      bind:value={newFolderName}
      placeholder="folder-name"
      disabled={createFolderMutation.isPending}
    />
  </form>
  {#snippet footer()}
    <Button type="button" variant="secondary" disabled={createFolderMutation.isPending} onclick={closeCreateFolder}>
      Cancel
    </Button>
    <Button type="submit" form="create-folder-form" loading={createFolderMutation.isPending} disabled={!newFolderName.trim()}>
      Create
    </Button>
  {/snippet}
</Dialog>

{#if shareKey}
  <Dialog open title={`Presigned URL: ${displayName(shareKey)}`} onClose={() => (shareKey = null)}>
    <div class="flex flex-col gap-3">
      <div class="flex items-center gap-2">
        <Label>Expires</Label>
        <SegmentedControl
          aria-label="Link expiry"
          options={expiryOptions}
          value={String(shareExpires)}
          onValueChange={selectShareExpiry}
        />
      </div>
      <Input
        readonly
        value={shareLoading ? 'Generating…' : shareUrl}
        class="font-mono text-xs"
        aria-label="Presigned URL"
        onfocus={(e) => (e.currentTarget as HTMLInputElement).select()}
      />
    </div>
    {#snippet footer()}
      <Button type="button" variant="secondary" onclick={() => (shareKey = null)}>Close</Button>
      <Button type="button" disabled={shareLoading || !shareUrl} onclick={() => copyText(shareUrl, 'Presigned URL')}>
        <Copy /> Copy
      </Button>
    {/snippet}
  </Dialog>
{/if}

{#if uploads.length > 0}
  <div class="fixed bottom-4 right-4 z-40 flex w-80 max-w-[calc(100vw-2rem)] flex-col gap-2 rounded-surface border border-border-strong bg-raised p-3 shadow-pop" role="region" aria-label="Uploads">
    <div class="flex items-center justify-between">
      <span class="text-sm font-medium">Uploads</span>
      {#if !uploadMutation.isPending}
        <Button variant="ghost" size="icon-xs" onclick={() => (uploads = [])} aria-label="Dismiss uploads">
          <X />
        </Button>
      {/if}
    </div>
    <ul class="flex max-h-64 flex-col gap-2 overflow-y-auto">
      {#each uploads as item (item.id)}
        <li class="flex flex-col gap-1">
          <div class="flex items-center justify-between gap-2 text-xs">
            <span class="min-w-0 flex-1 truncate">{item.name}</span>
            <span class={cn('num shrink-0', item.status === 'error' ? 'text-danger' : 'text-muted-foreground')}>
              {#if item.status === 'uploading'}
                {uploadPercent(item)}%
              {:else if item.status === 'queued'}
                Queued
              {:else if item.status === 'done'}
                Done
              {:else if item.status === 'error'}
                Failed
              {:else}
                Cancelled
              {/if}
            </span>
            {#if item.status === 'queued' || item.status === 'uploading'}
              <Button variant="ghost" size="icon-xs" onclick={() => cancelUpload(item)} aria-label={`Cancel upload of ${item.name}`}>
                <X />
              </Button>
            {/if}
          </div>
          <ProgressBar value={uploadPercent(item)} dangerAt={item.status === 'error' ? 0 : undefined} />
        </li>
      {/each}
    </ul>
  </div>
{/if}

{#if previewFile}
  <FilePreview
    {bucket}
    objectKey={previewFile.key}
    contentType={previewFile.contentType}
    size={previewFile.size}
    onClose={() => (previewFile = null)}
  />
{/if}

{#if pendingDelete}
  <ConfirmDialog
    open
    title="Delete object?"
    description={`This will delete "${displayName(pendingDelete)}" from this bucket.`}
    confirmLabel="Delete object"
    confirmVariant="destructive"
    loading={deleteObjectMutation.isPending}
    onClose={() => (pendingDelete = null)}
    onConfirm={confirmPendingDelete}
  />
{/if}

{#if showBulkDeleteConfirm}
  <ConfirmDialog
    open
    title={`${bulkDeleteLabel()}?`}
    description={bulkDeleteDescription()}
    confirmLabel={bulkDeleteLabel()}
    confirmVariant="destructive"
    loading={deleteSelectionMutation.isPending || (selectedFolderPrefixes.length > 0 && folderDeletePreviewLoading)}
    onClose={() => (showBulkDeleteConfirm = false)}
    onConfirm={confirmBulkDelete}
  />
{/if}

{#if pendingDeletePrefix}
  <ConfirmDialog
    open
    title="Delete folder?"
    description={singleFolderDeleteDescription(pendingDeletePrefix)}
    confirmLabel="Delete folder"
    confirmVariant="destructive"
    loading={deleteFolderMutation.isPending || folderDeletePreviewLoading}
    onClose={() => (pendingDeletePrefix = null)}
    onConfirm={confirmPendingFolderDelete}
  />
{/if}
