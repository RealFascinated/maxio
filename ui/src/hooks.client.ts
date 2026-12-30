/**
 * Import failures the browsers report when a lazily loaded route chunk cannot be fetched,
 * e.g. a dropped connection or a deploy that removed the old chunk hash.
 */
const CHUNK_LOAD_ERROR_PATTERN =
	/Failed to fetch dynamically imported module|error loading dynamically imported module|Importing a module script failed/

/**
 * Tags chunk load failures so the error page can offer a retry instead of a generic 500.
 * SvelteKit's own stale-deploy reload still runs before this hook, so no reload happens here.
 */
export function handleError({ error, status, message }: { error: unknown; status: number; message: string }): App.Error {
	if (error instanceof Error && CHUNK_LOAD_ERROR_PATTERN.test(error.message)) {
		return { message, status, chunkLoadFailed: true }
	}
	return { message, status }
}
