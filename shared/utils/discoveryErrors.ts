/** Whether a backend error is Discogs refusing the app's credential (`CrateError::DiscogsAuth`). */
export function isDiscogsAccessError(error: unknown): boolean {
	return typeof error === 'string' && error.startsWith('Discogs access error:')
}

/** The translation key for a failed metadata fetch or page scan. */
export function fetchErrorKey(error: unknown): string {
	return isDiscogsAccessError(error) ? 'discovery.discogsAccessError' : 'discovery.fetchError'
}
