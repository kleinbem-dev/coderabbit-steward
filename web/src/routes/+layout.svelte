<script lang="ts">
	import '../app.css';
	import type { Snippet } from 'svelte';
	import { page } from '$app/state';

	let { children }: { children?: Snippet } = $props();

	function readStoredToken(): string {
		try {
			return typeof localStorage !== 'undefined' ? (localStorage.getItem('cr_steward_token') ?? '') : '';
		} catch {
			return '';
		}
	}

	const initialToken = readStoredToken();
	let showToken = $state(false);
	let savedToken = $state(initialToken);
	let tokenInput = $state(initialToken);
	let tokenError = $state<string | null>(null);

	function toggleTokenEditor() {
		showToken = !showToken;
		if (showToken) {
			tokenInput = savedToken;
			tokenError = null;
		}
	}

	function saveToken(e: SubmitEvent) {
		e.preventDefault();
		tokenError = null;
		const trimmed = tokenInput.trim();
		try {
			if (trimmed) {
				localStorage.setItem('cr_steward_token', trimmed);
			} else {
				localStorage.removeItem('cr_steward_token');
			}
			savedToken = trimmed;
			tokenInput = trimmed;
			showToken = false;
			location.reload();
		} catch (err) {
			tokenError = err instanceof Error ? err.message : 'Unable to save token to browser storage';
		}
	}

	function clearToken() {
		tokenError = null;
		try {
			localStorage.removeItem('cr_steward_token');
			savedToken = '';
			tokenInput = '';
			showToken = false;
			location.reload();
		} catch (err) {
			tokenError = err instanceof Error ? err.message : 'Unable to clear token from browser storage';
		}
	}
</script>

<div class="min-h-screen bg-bg text-fg">
	<header class="border-b border-line px-6 py-3 flex items-center justify-between">
		<div class="flex items-center gap-6">
			<a href="/" class="font-semibold tracking-tight text-base text-heading">coderabbit-steward</a>
			<nav class="flex items-center gap-4 text-sm text-muted">
				<a href="/" class="hover:text-fg" class:font-medium={page.url.pathname === '/'} class:text-fg={page.url.pathname === '/'}>Fleet</a>
				<a href="/findings" class="hover:text-fg" class:font-medium={page.url.pathname === '/findings'} class:text-fg={page.url.pathname === '/findings'}>Findings</a>
				<a href="/settings" class="hover:text-fg" class:font-medium={page.url.pathname === '/settings'} class:text-fg={page.url.pathname === '/settings'}>Settings</a>
			</nav>
		</div>
		<div class="flex items-center gap-3 text-xs text-muted">
			<button
				type="button"
				class="px-2 py-1 rounded border border-line hover:text-fg hover:bg-surface-high"
				onclick={toggleTokenEditor}
			>
				{savedToken ? 'API Token ✓' : 'API Token'}
			</button>
			<span>Europe/Dublin</span>
		</div>
	</header>

	{#if showToken}
		<div class="border-b border-line px-6 py-3 bg-surface">
			<form class="max-w-6xl mx-auto flex flex-wrap items-center gap-2 text-sm" onsubmit={saveToken}>
				<input
					type="password"
					bind:value={tokenInput}
					placeholder="CR_STEWARD_API_TOKEN"
					aria-label="API Bearer Token"
					autocomplete="off"
					class="flex-1 min-w-64 px-2.5 py-1 rounded border border-line bg-bg text-fg"
				/>
				<button type="submit" class="px-3 py-1 rounded border border-line hover:bg-surface-high">Save</button>
				{#if savedToken}
					<button type="button" class="px-3 py-1 rounded border border-line hover:bg-surface-high" onclick={clearToken}>
						Clear
					</button>
				{/if}
			</form>
			{#if tokenError}
				<p role="alert" class="max-w-6xl mx-auto mt-2 text-xs text-status-danger">{tokenError}</p>
			{/if}
		</div>
	{/if}

	<main class="max-w-6xl mx-auto px-6 py-6">
		{#if children}
			{@render children()}
		{/if}
	</main>
</div>
