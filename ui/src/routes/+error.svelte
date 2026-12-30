<script lang="ts">
	import { page } from '$app/state'
	import { Button } from '$lib/components/ui/button'
	import { EmptyState } from '$lib/components/ui/empty-state'
</script>

<div class="flex h-screen items-center justify-center">
	<EmptyState title={page.error?.chunkLoadFailed ? "Couldn't load this page" : `Request failed: ${page.status}`}>
		{#snippet action()}
			<Button size="sm" onclick={() => window.location.reload()}>Retry</Button>
		{/snippet}
	</EmptyState>
</div>
