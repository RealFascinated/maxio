declare global {
	namespace App {
		interface Error {
			message: string;
			/** Set when a lazily loaded route chunk could not be fetched. */
			chunkLoadFailed?: boolean;
		}
	}
}

export {};
