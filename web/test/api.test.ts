import assert from 'node:assert/strict';
import test from 'node:test';
import { apiFetch, formatIrishTime } from '../src/lib/api.ts';

test('formatIrishTime handles null, invalid, and valid ISO timestamps', () => {
	assert.equal(formatIrishTime(null), '—');
	assert.equal(formatIrishTime('not-a-date'), 'not-a-date');
	const formatted = formatIrishTime('2026-01-15T14:30:00Z');
	assert.match(formatted, /15/);
	assert.match(formatted, /14:30/);
});

test('apiFetch attaches bearer token and handles 204 responses', async () => {
	const originalFetch = globalThis.fetch;
	const originalStorage = globalThis.localStorage;
	let capturedAuth: string | null = null;
	let hasSignal = false;

	Object.defineProperty(globalThis, 'localStorage', {
		configurable: true,
		value: { getItem: (k: string) => (k === 'cr_steward_token' ? 'secret-tok' : null) }
	});
	globalThis.fetch = (async (_input: string | URL | Request, init?: RequestInit) => {
		capturedAuth = new Headers(init?.headers).get('Authorization');
		hasSignal = init?.signal instanceof AbortSignal;
		return new Response(null, { status: 204 });
	}) as typeof fetch;

	try {
		const res = await apiFetch('/api/v1/test', { method: 'DELETE' });
		assert.equal(res, undefined);
		assert.equal(capturedAuth, 'Bearer secret-tok');
		assert.equal(hasSignal, true);
	} finally {
		globalThis.fetch = originalFetch;
		Object.defineProperty(globalThis, 'localStorage', {
			configurable: true,
			value: originalStorage
		});
	}
});

test('apiFetch throws with status and body on non-2xx responses', async () => {
	const originalFetch = globalThis.fetch;
	globalThis.fetch = (async () => new Response('unauthorized', { status: 401 })) as typeof fetch;

	try {
		await assert.rejects(() => apiFetch('/api/v1/budget'), /HTTP 401: unauthorized/);
	} finally {
		globalThis.fetch = originalFetch;
	}
});
