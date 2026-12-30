<script lang="ts" module>
	import { cn, type WithElementRef } from "$lib/utils.js";
	import type { HTMLAttributes } from "svelte/elements";
	import { type VariantProps, tv } from "tailwind-variants";

	/** Status dot. With `label`, renders dot + text. */
	export const badgeVariants = tv({
		base: "inline-block size-2 shrink-0 rounded-full",
		variants: {
			variant: {
				success: "bg-success",
				warning: "bg-warning",
				error: "bg-danger",
				info: "bg-info",
				neutral: "bg-subtle",
			},
		},
		defaultVariants: {
			variant: "success",
		},
	});

	export type BadgeVariant = VariantProps<typeof badgeVariants>["variant"];

	export type BadgeProps = WithElementRef<HTMLAttributes<HTMLSpanElement>> & {
		variant?: BadgeVariant;
		label?: string;
	};

	/** Text colour for the `label`, per variant. */
	const labelTextClasses: Record<NonNullable<BadgeVariant>, string> = {
		success: "text-success",
		warning: "text-warning",
		error: "text-danger",
		info: "text-info",
		neutral: "text-muted-foreground",
	};
</script>

<script lang="ts">
	let {
		ref = $bindable(null),
		class: className,
		variant = "success",
		label,
		...restProps
	}: BadgeProps = $props();

	const labelTextClass = $derived(labelTextClasses[variant ?? "neutral"]);
</script>

{#snippet dot()}
	<span
		bind:this={ref}
		data-slot="badge"
		class={cn(badgeVariants({ variant }), className)}
		{...restProps}
	></span>
{/snippet}

{#if label}
	<span class="inline-flex items-center gap-1.5">
		{@render dot()}
		<span class="text-xs font-medium {labelTextClass}">{label}</span>
	</span>
{:else}
	{@render dot()}
{/if}
