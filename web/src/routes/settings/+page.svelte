<script lang="ts">
	import { onMount } from 'svelte';
	import { apiFetch, type Settings } from '#lib';

	let settings = $state<Settings | null>(null);
	let error = $state<string | null>(null);
	let statusMsg = $state<string | null>(null);
	let saving = $state(false);
	let repoCap = $state<number | undefined>(6);
	let fleetCap = $state<number | undefined>(40);
	let quietMinutes = $state<number | undefined>(45);

	function syncInputs(s: Settings) {
		repoCap = s.repo_daily_cap;
		fleetCap = s.fleet_daily_cap;
		quietMinutes = s.quiet_minutes;
	}

	async function load() {
		try {
			const s = await apiFetch<Settings>('/api/v1/settings');
			settings = s;
			syncInputs(s);
			error = null;
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
		}
	}

	async function updateMode(mode: string) {
		if (saving) return;
		saving = true;
		statusMsg = null;
		try {
			const s = await apiFetch<Settings>('/api/v1/settings', {
				method: 'PATCH',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ mode })
			});
			const prev = settings;
			settings = s;
			if (!prev || repoCap === prev.repo_daily_cap) repoCap = s.repo_daily_cap;
			if (!prev || fleetCap === prev.fleet_daily_cap) fleetCap = s.fleet_daily_cap;
			if (!prev || quietMinutes === prev.quiet_minutes) quietMinutes = s.quiet_minutes;
			statusMsg = `Mode set to ${s.mode}.`;
			error = null;
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
		} finally {
			saving = false;
		}
	}

	async function saveCaps() {
		if (saving) return;
		const rCap = repoCap;
		const fCap = fleetCap;
		const qMin = quietMinutes;
		if (
			typeof rCap !== 'number' || !Number.isSafeInteger(rCap) || rCap < 0 || rCap > 500 ||
			typeof fCap !== 'number' || !Number.isSafeInteger(fCap) || fCap < 0 || fCap > 500 ||
			typeof qMin !== 'number' || !Number.isSafeInteger(qMin) || qMin < 0 || qMin > 1440
		) {
			error = 'Caps must be integers 0–500 and quiet minutes 0–1440.';
			return;
		}
		saving = true;
		statusMsg = null;
		try {
			const s = await apiFetch<Settings>('/api/v1/settings', {
				method: 'PATCH',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({
					repo_daily_cap: rCap,
					fleet_daily_cap: fCap,
					quiet_minutes: qMin
				})
			});
			settings = s;
			syncInputs(s);
			statusMsg = 'Settings saved.';
			error = null;
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
		} finally {
			saving = false;
		}
	}

	onMount(load);
</script>

<div class="space-y-4">
	<h1 class="text-xl font-semibold text-heading">Settings</h1>

	{#if error}
		<p role="alert" class="text-sm text-status-danger">{error}</p>
	{/if}
	{#if statusMsg}
		<p role="status" class="text-sm text-status-success">{statusMsg}</p>
	{/if}

	{#if !settings}
		<p class="text-sm text-muted">Loading settings…</p>
	{:else}
		<div class="border border-line rounded p-4 bg-surface space-y-3 text-sm">
			<div class="flex items-center justify-between">
				<span>Mode</span>
				<div class="flex gap-2">
					{#each ['observe', 'on-demand', 'full'] as m (m)}
						<button
							class="px-3 py-1 rounded border border-line hover:bg-surface-high disabled:opacity-50"
							class:font-semibold={settings.mode === m}
							class:bg-surface-high={settings.mode === m}
							disabled={saving}
							onclick={() => updateMode(m)}
						>
							{m}
						</button>
					{/each}
				</div>
			</div>
			<div class="flex items-center justify-between">
				<label for="repo-cap">Repo daily proactive cap</label>
				<input
					id="repo-cap"
					type="number"
					min="0"
					max="500"
					step="1"
					disabled={saving}
					bind:value={repoCap}
					class="w-24 px-2 py-1 rounded border border-line bg-bg text-fg text-right disabled:opacity-50"
				/>
			</div>
			<div class="flex items-center justify-between">
				<label for="fleet-cap">Fleet daily proactive cap</label>
				<input
					id="fleet-cap"
					type="number"
					min="0"
					max="500"
					step="1"
					disabled={saving}
					bind:value={fleetCap}
					class="w-24 px-2 py-1 rounded border border-line bg-bg text-fg text-right disabled:opacity-50"
				/>
			</div>
			<div class="flex items-center justify-between">
				<label for="quiet-mins">Quiet minutes (background proactive)</label>
				<input
					id="quiet-mins"
					type="number"
					min="0"
					max="1440"
					step="1"
					disabled={saving}
					bind:value={quietMinutes}
					class="w-24 px-2 py-1 rounded border border-line bg-bg text-fg text-right disabled:opacity-50"
				/>
			</div>
			<div class="flex justify-end pt-1">
				<button
					class="px-3 py-1 rounded border border-line hover:bg-surface-high disabled:opacity-50"
					disabled={saving}
					onclick={saveCaps}
				>
					Save
				</button>
			</div>
		</div>
	{/if}
</div>
