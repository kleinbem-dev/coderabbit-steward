<script lang="ts">
	import { onMount } from 'svelte';
	import { SvelteSet } from 'svelte/reactivity';
	import { apiFetch, type FindingRow } from '#lib';

	let findings = $state<FindingRow[]>([]);
	let statusFilter = $state('');
	let error = $state<string | null>(null);
	let actionError = $state<string | null>(null);
	const pendingIds = new SvelteSet<number>();
	let loadSeq = 0;

	async function load() {
		const seq = ++loadSeq;
		try {
			const qs = statusFilter ? `?status=${encodeURIComponent(statusFilter)}` : '';
			const data = await apiFetch<FindingRow[]>(`/api/v1/findings${qs}`);
			if (seq !== loadSeq) return;
			findings = data;
			error = null;
		} catch (e) {
			if (seq !== loadSeq) return;
			error = e instanceof Error ? e.message : String(e);
		}
	}

	async function setStatus(id: number, status: string) {
		if (pendingIds.has(id)) return;
		pendingIds.add(id);
		actionError = null;
		try {
			await apiFetch(`/api/v1/findings/${id}`, {
				method: 'PATCH',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ status })
			});
			await load();
		} catch (e) {
			actionError = e instanceof Error ? e.message : String(e);
		} finally {
			pendingIds.delete(id);
		}
	}

	onMount(load);
</script>

<div class="space-y-4">
	<div class="flex items-center justify-between">
		<h1 class="text-xl font-semibold text-heading">Findings</h1>
		<select
			bind:value={statusFilter}
			onchange={load}
			aria-label="Filter findings by status"
			class="border border-line rounded px-2 py-1 text-sm bg-surface text-fg"
		>
			<option value="">All statuses</option>
			<option value="new">new</option>
			<option value="real">real</option>
			<option value="false">false</option>
			<option value="fixed">fixed</option>
			<option value="needs-martin">needs-martin</option>
		</select>
	</div>

	{#if actionError}
		<p role="alert" class="text-sm text-status-danger">{actionError}</p>
	{/if}

	{#if error}
		<p role="alert" class="text-sm text-status-danger">{error}</p>
	{:else if findings.length === 0}
		<p class="text-sm text-muted">No findings recorded.</p>
	{:else}
		<div class="space-y-2">
			{#each findings as f (f.id)}
				<div class="border border-line rounded p-3 bg-surface flex items-start justify-between gap-4">
					<div>
						<div class="text-xs text-muted">{f.repo} · {f.path}{f.line ? `:${f.line}` : ''} · {f.severity}</div>
						<div class="font-medium text-sm mt-0.5">{f.title}</div>
					</div>
					<div class="flex items-center gap-2 text-xs">
						<span class="px-2 py-0.5 rounded border border-line">{f.status}</span>
						<button
							class="px-2 py-0.5 rounded border border-line hover:bg-surface-high disabled:opacity-50"
							disabled={pendingIds.has(f.id)}
							onclick={() => setStatus(f.id, 'real')}
						>
							real
						</button>
						<button
							class="px-2 py-0.5 rounded border border-line hover:bg-surface-high disabled:opacity-50"
							disabled={pendingIds.has(f.id)}
							onclick={() => setStatus(f.id, 'false')}
						>
							false
						</button>
					</div>
				</div>
			{/each}
		</div>
	{/if}
</div>
