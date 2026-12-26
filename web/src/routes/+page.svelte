<script lang="ts">
	import { onMount } from 'svelte';
	import { apiFetch, formatIrishTime, type FleetRepoBudget } from '#lib';

	let repos = $state<FleetRepoBudget[]>([]);
	let loading = $state(true);
	let error = $state<string | null>(null);
	let togglingRepo = $state<string | null>(null);
	let kind = $state<'all' | 'own' | 'forks'>('all');
	const shown = $derived(
		repos.filter((r) => kind === 'all' || (kind === 'forks') === r.is_fork)
	);
	const forkCount = $derived(repos.filter((r) => r.is_fork).length);

	let loadSeq = 0;

	async function load() {
		const seq = ++loadSeq;
		try {
			const data = await apiFetch<FleetRepoBudget[]>('/api/v1/budget');
			if (seq !== loadSeq) return;
			repos = data;
			error = null;
		} catch (e) {
			if (seq !== loadSeq) return;
			error = e instanceof Error ? e.message : String(e);
		} finally {
			if (seq === loadSeq) {
				loading = false;
			}
		}
	}

	async function toggleRepo(r: FleetRepoBudget, field: 'proactive_enabled' | 'shepherd_enabled') {
		if (togglingRepo) return;
		togglingRepo = r.repo;
		try {
			await apiFetch(`/api/v1/repo/${r.owner}/${r.name}`, {
				method: 'PATCH',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ [field]: !r[field] })
			});
			await load();
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
		} finally {
			togglingRepo = null;
		}
	}

	onMount(() => {
		load();
	});
</script>

<div class="space-y-4">
	<div class="flex items-center justify-between">
		<h1 class="text-xl font-semibold">Fleet Budget Overview</h1>
		<div class="flex items-center gap-2 text-sm">
			<label for="repo-kind" class="text-[var(--fg-muted)]">Show</label>
			<select
				id="repo-kind"
				class="px-2 py-1 rounded border border-[var(--border)] bg-transparent"
				bind:value={kind}
			>
				<option value="all">All ({repos.length})</option>
				<option value="own">Own ({repos.length - forkCount})</option>
				<option value="forks">Forks ({forkCount})</option>
			</select>
		<button class="px-3 py-1.5 text-sm rounded border border-[var(--border)]" onclick={load}>
			Refresh
		</button>
		</div>
	</div>

	{#if error}
		<p class="text-sm text-red-500">{error}</p>
	{:else if loading}
		<p class="text-sm text-[var(--fg-muted)]">Loading fleet budget…</p>
	{:else if repos.length === 0}
		<p class="text-sm text-[var(--fg-muted)]">No repositories tracked yet.</p>
	{:else}
		<div class="overflow-x-auto border border-[var(--border)] rounded">
			<table class="w-full text-sm text-left">
				<thead class="border-b border-[var(--border)] text-xs uppercase text-[var(--fg-muted)]">
					<tr>
						<th class="px-4 py-2.5">Repository</th>
						<th class="px-4 py-2.5">Budget</th>
						<th class="px-4 py-2.5">Limit / Stars</th>
						<th class="px-4 py-2.5">Confidence</th>
						<th class="px-4 py-2.5">Queue</th>
						<th class="px-4 py-2.5">Coverage</th>
						<th class="px-4 py-2.5">Findings</th>
						<th class="px-4 py-2.5">Proactive</th>
						<th class="px-4 py-2.5" title="pr-shepherd: re-run infra-failed PR jobs, answer review threads">Shepherd</th>
					</tr>
				</thead>
				<tbody>
					{#each shown as r (r.repo)}
						<tr class="border-b border-[var(--border)] last:border-b-0">
							<td class="px-4 py-2.5 font-medium">
								<a href="/repo/{r.owner}/{r.name}" class="hover:underline">{r.repo}</a>
								{#if r.is_fork}
									<span
										class="ml-1.5 px-1.5 py-0.5 text-xs rounded border border-[var(--border)] text-[var(--fg-muted)]"
										title={r.fork_parent ? `Fork of ${r.fork_parent}` : 'Fork'}
									>
										fork{r.fork_parent ? ` of ${r.fork_parent}` : ''}
									</span>
								{/if}
							</td>
							<td class="px-4 py-2.5">
								{#if r.free}
									<span class="text-emerald-500 font-medium">Free now ({r.remaining}/{r.limit})</span>
								{:else}
									<span class="text-amber-500">Next {formatIrishTime(r.next_free_at)}</span>
								{/if}
							</td>
							<td class="px-4 py-2.5">{r.limit}/hr · {r.stars}★</td>
							<td class="px-4 py-2.5">{r.confidence}</td>
							<td class="px-4 py-2.5">{r.queue_length}</td>
							<td class="px-4 py-2.5">{r.coverage_pct.toFixed(0)}%</td>
							<td class="px-4 py-2.5">{r.open_findings}</td>
							<td class="px-4 py-2.5">
								<button
									class="px-2 py-0.5 text-xs rounded border border-[var(--border)] disabled:opacity-50"
									class:text-emerald-500={r.proactive_enabled}
									class:text-[var(--fg-muted)]={!r.proactive_enabled}
									disabled={togglingRepo !== null}
									onclick={() => toggleRepo(r, 'proactive_enabled')}
								>
									{r.proactive_enabled ? 'On' : 'Paused'}
								</button>
							</td>
							<td class="px-4 py-2.5">
								<button
									class="px-2 py-0.5 text-xs rounded border border-[var(--border)] disabled:opacity-50"
									class:text-emerald-500={r.shepherd_enabled}
									class:text-[var(--fg-muted)]={!r.shepherd_enabled}
									disabled={togglingRepo !== null}
									onclick={() => toggleRepo(r, 'shepherd_enabled')}
								>
									{r.shepherd_enabled ? 'On' : 'Off'}
								</button>
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
		</div>
	{/if}
</div>
