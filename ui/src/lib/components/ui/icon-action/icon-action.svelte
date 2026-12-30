<script lang="ts">
  import { Button } from '$lib/components/ui/button'
  import * as Tooltip from '$lib/components/ui/tooltip'
  import type { LucideIcon } from '$lib/lucide'

  /**
   * Icon-only button that shows its label as a tooltip. The label is also the accessible name,
   * so every icon button has a name for screen readers. `danger` tints the hover state for
   * destructive actions.
   */
  interface Props {
    label: string
    icon: LucideIcon
    onclick: () => void
    danger?: boolean
  }

  let { label, icon: Icon, onclick, danger = false }: Props = $props()
</script>

<Tooltip.Root>
  <Tooltip.Trigger>
    {#snippet child({ props })}
      <Button
        {...props}
        variant="ghost"
        size="icon-xs"
        class={danger ? 'hover:text-danger' : undefined}
        aria-label={label}
        {onclick}
      >
        <Icon />
      </Button>
    {/snippet}
  </Tooltip.Trigger>
  <Tooltip.Content>{label}</Tooltip.Content>
</Tooltip.Root>
