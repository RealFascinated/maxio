import Database from 'lucide-svelte/icons/database'
import UsersIcon from 'lucide-svelte/icons/users'
import Shield from 'lucide-svelte/icons/shield'
import BarChart2 from 'lucide-svelte/icons/bar-chart-2'
import ClipboardList from 'lucide-svelte/icons/clipboard-list'
import Settings from 'lucide-svelte/icons/settings'
import type { LucideIcon } from '$lib/lucide'
import { isRootOnlyPath, routes } from '$lib/navigation'

export interface SidebarNavEntry {
  id: string
  label: string
  icon: LucideIcon
  href: string
  active: boolean
  /** `footer` items sit at the bottom of the rail. */
  placement: 'main' | 'footer'
}

export interface NavContext {
  pathname: string
  isRootUser: boolean
}

interface NavItemDef {
  id: string
  label: string
  icon: LucideIcon
  href: string
  placement?: 'main' | 'footer'
  rootOnly?: boolean
  /** Defaults to an exact pathname match on `href`. */
  isActive?: (ctx: NavContext) => boolean
}

const mainNavItems: NavItemDef[] = [
  {
    id: 'buckets',
    label: 'Buckets',
    icon: Database,
    href: routes.home(),
    // Buckets also covers every bucket and object page, not just the home route.
    isActive: (ctx) => !isRootOnlyPath(ctx.pathname),
  },
  {
    id: 'users',
    label: 'Users',
    icon: UsersIcon,
    href: routes.users(),
    rootOnly: true,
  },
  {
    id: 'policies',
    label: 'Policies',
    icon: Shield,
    href: routes.policies(),
    rootOnly: true,
  },
  {
    id: 'metrics',
    label: 'Metrics',
    icon: BarChart2,
    href: routes.metrics(),
    rootOnly: true,
  },
  {
    id: 'jobs',
    label: 'Jobs',
    icon: ClipboardList,
    href: routes.jobs(),
    rootOnly: true,
  },
  {
    id: 'settings',
    label: 'Settings',
    icon: Settings,
    href: routes.serverSettings(),
    placement: 'footer',
    rootOnly: true,
  },
]

export function buildSidebarNavItems(ctx: NavContext): SidebarNavEntry[] {
  return mainNavItems
    .filter((item) => !item.rootOnly || ctx.isRootUser)
    .map((item) => ({
      id: item.id,
      label: item.label,
      icon: item.icon,
      href: item.href,
      active: item.isActive?.(ctx) ?? ctx.pathname === item.href,
      placement: item.placement ?? 'main',
    }))
}
