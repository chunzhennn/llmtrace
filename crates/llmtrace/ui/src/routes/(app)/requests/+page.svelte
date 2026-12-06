<script lang="ts">
	import DownloadIcon from '@lucide/svelte/icons/download';
	import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw';
	import { onMount } from 'svelte';
	import { requestKindLabel } from '$lib/utils/format';
	import { page } from '$app/state';
	import { goto } from '$app/navigation';
	import { base } from '$app/paths';
	import PageHeader from '$lib/components/PageHeader.svelte';
	import DataTable, { type Column } from '$lib/components/DataTable.svelte';
	import Pagination from '$lib/components/Pagination.svelte';
	import StatusPill from '$lib/components/StatusPill.svelte';
	import RequestFilters from '$lib/components/RequestFilters.svelte';
	import { createResource } from '$lib/utils/resource.svelte';
	import * as requestsApi from '$lib/api/endpoints/requests';
	import { exportJsonl } from '$lib/api/download';
	import { toasts } from '$lib/state/toast.svelte';
	import type { RequestListResponse, RequestFacets, RequestSummary } from '$lib/api/types';
	import { formatDateTime, formatDuration, formatBytes, truncateMiddle } from '$lib/utils/format';
	import type { QueryParams } from '$lib/api/client';

	const DEFAULT_LIMIT = 50;
	const AUTO_REFRESH_MS = 15_000;

	let exporting = $state(false);
	let autoRefresh = $state(false);

	interface QuickChip {
		id: string;
		label: string;
		param: string;
		value: string;
	}

	const quickChips: QuickChip[] = [
		{ id: 'errors', label: 'Errors', param: 'has_error', value: 'true' },
		{ id: '5xx', label: '5xx', param: 'status_class', value: '5xx' },
		{ id: '4xx', label: '4xx', param: 'status_class', value: '4xx' },
		{ id: 'slow', label: 'Slow (>2s)', param: 'min_duration_ms', value: '2000' },
		{ id: 'stream', label: 'Streaming', param: 'request_kind', value: 'http_stream' }
	];

	function currentListParams(): QueryParams {
		const sp = page.url.searchParams;
		const params: QueryParams = {};
		for (const key of [
			'q',
			'status',
			'status_class',
			'has_error',
			'upstream_host',
			'model',
			'request_kind',
			'session_id',
			'api_key_hash',
			'since',
			'until',
			'min_duration_ms',
			'max_duration_ms'
		]) {
			const value = sp.get(key);
			if (value) params[key] = value;
		}
		params.limit = Number(sp.get('limit') ?? DEFAULT_LIMIT);
		params.offset = Number(sp.get('offset') ?? 0);
		return params;
	}

	const list = createResource<RequestListResponse>((signal) =>
		requestsApi.listRequests(currentListParams(), signal)
	);
	const facets = createResource<RequestFacets>((signal) =>
		requestsApi.requestFacets({ since_hours: 168 }, signal)
	);

	$effect(() => {
		void page.url.search;
		list.load();
	});

	$effect(() => {
		if (!autoRefresh) return;
		const timer = setInterval(() => {
			if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
			void list.load();
		}, AUTO_REFRESH_MS);
		return () => clearInterval(timer);
	});

	onMount(() => {
		void facets.load();
	});

	const activeFilterCount = $derived(
		[...page.url.searchParams.keys()].filter((k) => k !== 'offset' && k !== 'limit').length
	);

	function applyFilters(search: string) {
		goto(`${base}/requests${search ? `?${search}` : ''}`, { keepFocus: true, noScroll: true });
	}

	function resetFilters() {
		goto(`${base}/requests`, { noScroll: true });
	}

	function toggleQuickChip(chip: QuickChip) {
		const params = new URLSearchParams(page.url.searchParams);
		if (params.get(chip.param) === chip.value) {
			params.delete(chip.param);
		} else {
			params.set(chip.param, chip.value);
		}
		params.delete('offset');
		const qs = params.toString();
		goto(`${base}/requests${qs ? `?${qs}` : ''}`, { keepFocus: true, noScroll: true });
	}

	function setOffset(offset: number) {
		const params = new URLSearchParams(page.url.searchParams);
		if (offset <= 0) params.delete('offset');
		else params.set('offset', String(offset));
		goto(`${base}/requests?${params.toString()}`, { keepFocus: true, noScroll: true });
	}

	async function runExport() {
		exporting = true;
		try {
			const params = currentListParams();
			const rows = await exportJsonl.requests(params);
			toasts.success(`Exported ${rows} request${rows === 1 ? '' : 's'}.`);
		} catch (err) {
			toasts.error(err instanceof Error ? err.message : 'Export failed.');
		} finally {
			exporting = false;
		}
	}

	const columns: Column[] = [
		{ label: 'Started' },
		{ label: 'Status' },
		{ label: 'Method' },
		{ label: 'Request' },
		{ label: 'Model' },
		{ label: 'Upstream' },
		{ label: 'Duration', align: 'right' },
		{ label: 'Size', align: 'right' }
	];
</script>

<svelte:head><title>Requests · llmtrace</title></svelte:head>

<PageHeader title="Requests" description="Explore captured proxy requests with filters, facets, and export.">
	{#snippet actions()}
		<button type="button" class="btn" class:btn-primary={autoRefresh} onclick={() => (autoRefresh = !autoRefresh)} title="Toggle 15s live auto-refresh">
			<RefreshCwIcon size={15} class={autoRefresh ? 'animate-spin' : ''} />
			{autoRefresh ? 'Live (15s)' : 'Auto-refresh'}
		</button>
		<button type="button" class="btn" onclick={() => list.load()} disabled={list.loading}>
			<RefreshCwIcon size={15} />
			Refresh
		</button>
		<button type="button" class="btn" onclick={runExport} disabled={exporting}>
			<DownloadIcon size={16} />
			{exporting ? 'Exporting…' : 'Export page (JSONL)'}
		</button>
	{/snippet}
</PageHeader>

<div class="mb-3 flex flex-wrap items-center gap-1.5" role="group" aria-label="Quick filters">
	<span class="text-fg-muted mr-1 text-xs">Quick filters:</span>
	{#each quickChips as chip (chip.id)}
		{@const active = page.url.searchParams.get(chip.param) === chip.value}
		<button
			type="button"
			class="btn btn-sm"
			class:btn-primary={active}
			onclick={() => toggleQuickChip(chip)}
		>
			{chip.label}
		</button>
	{/each}
	{#if activeFilterCount > 0}
		<button type="button" class="btn btn-sm btn-ghost text-xs" onclick={resetFilters}>Clear all</button>
	{/if}
</div>

{#key page.url.search}
	<RequestFilters
		params={page.url.searchParams}
		facets={facets.data}
		{activeFilterCount}
		onApply={applyFilters}
		onReset={resetFilters}
	/>
{/key}

<DataTable
	{columns}
	rows={list.data?.items ?? []}
	loading={list.loading}
	error={list.error}
	emptyTitle="No requests match"
	emptyMessage="Try widening your filters or time range."
	onRetry={() => list.load()}
	skeletonRows={10}
>
	{#snippet row(item: RequestSummary)}
		<td class="px-3 py-2 whitespace-nowrap">
			<a class="font-medium hover:underline" style="color: var(--color-brand);" href={`${base}/requests/${item.id}?from=${encodeURIComponent(page.url.pathname + page.url.search)}`}>
				{formatDateTime(item.started_at)}
			</a>
		</td>
		<td class="px-3 py-2"><StatusPill status={item.status} error={item.error} /></td>
		<td class="px-3 py-2 font-mono text-xs">{item.method}</td>
		<td class="px-3 py-2 max-w-[22rem]">
			<a class="block truncate font-mono text-xs hover:underline" style="color: var(--color-brand);" href={`${base}/requests/${item.id}?from=${encodeURIComponent(page.url.pathname + page.url.search)}`} title={item.original_uri}>{truncateMiddle(item.original_uri, 60)}</a>
			<span class="text-fg-muted text-xs">{requestKindLabel(item.request_kind)}</span>
		</td>
		<td class="px-3 py-2 whitespace-nowrap">{item.model ?? '—'}</td>
		<td class="px-3 py-2 max-w-[12rem] truncate" title={item.upstream_host ?? ''}>{item.upstream_host ?? '—'}</td>
		<td class="px-3 py-2 text-right tabular-nums">{formatDuration(item.duration_ms)}</td>
		<td class="px-3 py-2 text-right tabular-nums text-xs">{formatBytes(item.bytes_in + item.bytes_out)}</td>
	{/snippet}
</DataTable>

{#if list.data}
	<Pagination
		offset={list.data.page.offset}
		limit={list.data.page.limit}
		count={list.data.items.length}
		hasMore={list.data.page.has_more}
		onChange={setOffset}
	/>
{/if}
