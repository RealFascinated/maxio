<script lang="ts">
	import type { HTMLInputAttributes } from "svelte/elements";
	import { cn, type WithElementRef } from "$lib/utils.js";

	let {
		ref = $bindable(null),
		value = $bindable(),
		type,
		class: className,
		...restProps
	}: WithElementRef<HTMLInputAttributes> = $props();
</script>

<input
	bind:this={ref}
	data-slot="input"
	class={cn(
		"block h-7 w-full min-w-0 rounded-control border border-border-strong bg-inset px-2 text-sm text-foreground outline-none transition-colors placeholder:text-subtle hover:border-subtle focus:border-accent focus-visible:outline-2 focus-visible:outline-accent focus-visible:outline-offset-0 disabled:cursor-not-allowed disabled:opacity-50 aria-invalid:border-danger file:mr-2 file:border-0 file:bg-transparent file:text-xs file:font-medium",
		className
	)}
	{type}
	bind:value
	{...restProps}
/>
