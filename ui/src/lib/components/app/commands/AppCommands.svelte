<script lang="ts">
  import { onMount } from 'svelte'
  import { goto } from '$app/navigation'
  import { createQuery } from '@tanstack/svelte-query'
  import BarChart2 from 'lucide-svelte/icons/bar-chart-2'
  import ClipboardList from 'lucide-svelte/icons/clipboard-list'
  import Database from 'lucide-svelte/icons/database'
  import Keyboard from 'lucide-svelte/icons/keyboard'
  import LogOut from 'lucide-svelte/icons/log-out'
  import Plus from 'lucide-svelte/icons/plus'
  import Settings from 'lucide-svelte/icons/settings'
  import Shield from 'lucide-svelte/icons/shield'
  import SunMoon from 'lucide-svelte/icons/sun-moon'
  import UsersIcon from 'lucide-svelte/icons/users'
  import { listBuckets } from '$lib/api/buckets'
  import { bucketKeys } from '$lib/api/keys'
  import ShortcutsDialog from '$lib/components/app/commands/ShortcutsDialog.svelte'
  import { CommandPalette, type CommandItem } from '$lib/components/ui/command-palette'
  import { appUi } from '$lib/app-ui.svelte'
  import { routes } from '$lib/navigation'
  import { register } from '$lib/shortcuts'

  interface Props {
    isRoot: boolean
    onLogout: () => void
    onToggleTheme: () => void
    onToggleSidebar: () => void
  }

  let { isRoot, onLogout, onToggleTheme, onToggleSidebar }: Props = $props()

  const bucketsQuery = createQuery(() => ({ queryKey: bucketKeys.list(), queryFn: listBuckets }))

  const go = (href: string) => () => goto(href)

  // One list feeds both the palette entries and the `g` chords so they cannot drift apart.
  const destinations = [
    { key: 'b', name: 'Buckets', href: routes.home(), icon: Database, rootOnly: false },
    { key: 'u', name: 'Users', href: routes.users(), icon: UsersIcon, rootOnly: true },
    { key: 'p', name: 'Policies', href: routes.policies(), icon: Shield, rootOnly: true },
    { key: 'm', name: 'Metrics', href: routes.metrics(), icon: BarChart2, rootOnly: true },
    { key: 'j', name: 'Jobs', href: routes.jobs(), icon: ClipboardList, rootOnly: true },
    { key: 's', name: 'Settings', href: routes.serverSettings(), icon: Settings, rootOnly: true },
  ]

  const items = $derived.by<CommandItem[]>(() => {
    const navigation: CommandItem[] = destinations
      .filter((destination) => isRoot || !destination.rootOnly)
      .map((destination) => ({
        id: `go-${destination.name.toLowerCase()}`,
        label: `Go to ${destination.name}`,
        group: 'Navigate',
        icon: destination.icon,
        shortcut: `g ${destination.key}`,
        onSelect: go(destination.href),
      }))
    const actions: CommandItem[] = [
      // Pages open their create dialog when `?new` is present.
      { id: 'create-bucket', label: 'Create bucket', group: 'Actions', icon: Plus, keywords: 'new add', onSelect: go(`${routes.home()}?new`) },
      { id: 'toggle-theme', label: 'Toggle theme', group: 'Actions', icon: SunMoon, keywords: 'dark light', onSelect: onToggleTheme },
      { id: 'shortcuts', label: 'Keyboard shortcuts', group: 'Actions', icon: Keyboard, shortcut: '?', onSelect: () => (appUi.shortcutsOpen = true) },
      { id: 'sign-out', label: 'Sign out', group: 'Actions', icon: LogOut, keywords: 'logout', onSelect: onLogout },
    ]
    const buckets: CommandItem[] = (bucketsQuery.data?.buckets ?? []).map((bucket) => ({
      id: `bucket:${bucket.name}`,
      label: bucket.name,
      group: 'Buckets',
      icon: Database,
      onSelect: go(routes.bucket(bucket.name)),
    }))
    return [...navigation, ...actions, ...buckets]
  })

  onMount(() => {
    const openPalette = () => (appUi.paletteOpen = true)
    const unregister = [
      register('mod+k', openPalette, { description: 'Open command palette', group: 'General' }),
      register('/', openPalette, { description: 'Search', group: 'General' }),
      register('?', () => (appUi.shortcutsOpen = true), { description: 'Show keyboard shortcuts', group: 'General' }),
      register('[', onToggleSidebar, { description: 'Toggle sidebar', group: 'General' }),
      ...destinations.map((destination) =>
        register(`g ${destination.key}`, () => (!destination.rootOnly || isRoot) && goto(destination.href), {
          description: `Go to ${destination.name}`,
          group: 'Navigation',
        }),
      ),
    ]
    return () => unregister.forEach((off) => off())
  })
</script>

<CommandPalette bind:open={appUi.paletteOpen} {items} />
<ShortcutsDialog />
