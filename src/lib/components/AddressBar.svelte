<script>
	import { onMount } from 'svelte'
	import { invoke } from '@tauri-apps/api/core'
	import { listen } from '@tauri-apps/api/event'
	import { Lock, Globe, Settings, Star } from 'lucide-svelte'
	import { resolveInput, isAeroUrl } from '$lib/utils/url.js'
	import { history } from '$lib/stores/history.js'
	import { bookmarks } from '$lib/stores/bookmarks.js'

	let { url = '', isLoading = false, activeTabTitle = '' } = $props()
	let bookmarkId = $state(null)

	let inputValue = $state('')
	let isFocused = $state(false)
	let inputEl = $state(null)
	let suggestions = $state([])
	let selectedIndex = $state(-1)
	let debounceTimer = $state(null)

	// Show/hide the suggestions popup window (renders on top of content webviews)
	$effect(() => {
		if (suggestions.length > 0 && isFocused) {
			invoke('show_suggestions_popup', {
				items: suggestions.map((s) => ({ title: s.title || '', url: s.url })),
				selectedIndex,
			}).catch(() => {})
		} else {
			invoke('close_suggestions_popup').catch(() => {})
		}
	})

	// When only selectedIndex changes (not the items), update highlight without recreating popup
	$effect(() => {
		if (suggestions.length > 0 && isFocused && selectedIndex >= 0) {
			invoke('update_suggestions_selection', { selectedIndex }).catch(() => {})
		}
	})

	// Listen for suggestion clicks from the popup window
	onMount(async () => {
		const unlisten = await listen('suggestion_selected', (event) => {
			const { url: selectedUrl } = event.payload
			if (selectedUrl) {
				suggestions = []
				selectedIndex = -1
				invoke('navigate_to', { url: selectedUrl }).catch((err) => {
					console.error('Navigation failed:', err)
				})
				inputEl?.blur()
			}
		})
		return () => unlisten()
	})

	// Sync input value with active tab URL when not focused
	$effect(() => {
		if (!isFocused) {
			inputValue = url || ''
		}
	})

	let isHttps = $derived(url?.startsWith('https://'))
	let isInternal = $derived(isAeroUrl(url || ''))
	let canBookmark = $derived(url && (url.startsWith('http://') || url.startsWith('https://')) && !isInternal)

	// Check bookmark status when URL changes
	$effect(() => {
		if (url && canBookmark) {
			bookmarks.isBookmarked(url).then((id) => {
				bookmarkId = id
			})
		} else {
			bookmarkId = null
		}
	})

	async function toggleBookmark() {
		if (!url || !canBookmark) return
		const result = await bookmarks.toggleBookmark(url, activeTabTitle || url)
		bookmarkId = result ? result.id : null
	}

	async function fetchSuggestions(query) {
		if (!query || query.length < 2) {
			suggestions = []
			return
		}
		try {
			suggestions = await history.suggest(query, 6)
		} catch {
			suggestions = []
		}
	}

	function handleInput() {
		selectedIndex = -1
		clearTimeout(debounceTimer)
		debounceTimer = setTimeout(() => fetchSuggestions(inputValue), 150)
	}

	async function handleSubmit(e) {
		e.preventDefault()

		// If a suggestion is selected, use its URL
		if (selectedIndex >= 0 && selectedIndex < suggestions.length) {
			const selected = suggestions[selectedIndex]
			suggestions = []
			selectedIndex = -1
			try {
				await invoke('navigate_to', { url: selected.url })
				inputEl?.blur()
			} catch (err) {
				console.error('Navigation failed:', err)
			}
			return
		}

		suggestions = []
		const resolved = resolveInput(inputValue)
		if (!resolved) return

		try {
			await invoke('navigate_to', { url: resolved })
			inputEl?.blur()
		} catch (err) {
			console.error('Navigation failed:', err)
		}
	}

	function handleFocus() {
		isFocused = true
		// Select all text on focus
		setTimeout(() => inputEl?.select(), 0)
	}

	function handleBlur() {
		// Delay to allow popup suggestion click to fire via event
		setTimeout(() => {
			isFocused = false
			suggestions = []
			selectedIndex = -1
		}, 200)
	}

	function handleKeydown(e) {
		if (e.key === 'Escape') {
			if (suggestions.length > 0) {
				suggestions = []
				selectedIndex = -1
			} else {
				inputValue = url || ''
				inputEl?.blur()
			}
		} else if (e.key === 'ArrowDown') {
			e.preventDefault()
			if (suggestions.length > 0) {
				selectedIndex = Math.min(selectedIndex + 1, suggestions.length - 1)
			}
		} else if (e.key === 'ArrowUp') {
			e.preventDefault()
			if (suggestions.length > 0) {
				selectedIndex = Math.max(selectedIndex - 1, -1)
			}
		}
	}

	// Expose focus method for keyboard shortcuts
	export function focus() {
		inputEl?.focus()
	}
</script>

<form onsubmit={handleSubmit} class="flex-1 flex items-center relative">
	<div class="flex items-center gap-2 flex-1 h-7 px-3 bg-neutral-900 rounded-full border border-neutral-700 focus-within:border-blue-500 transition-colors">
		<!-- Security icon -->
		<div class="shrink-0 text-neutral-500">
			{#if isInternal}
				<Settings size={12} />
			{:else if isHttps}
				<Lock size={12} />
			{:else}
				<Globe size={12} />
			{/if}
		</div>

		<!-- URL input -->
		<input
			bind:this={inputEl}
			bind:value={inputValue}
			onfocus={handleFocus}
			onblur={handleBlur}
			onkeydown={handleKeydown}
			oninput={handleInput}
			placeholder="Search or enter URL"
			spellcheck="false"
			autocomplete="off"
			class="flex-1 bg-transparent text-sm text-neutral-200 placeholder-neutral-500 outline-none"
		/>

		<!-- Bookmark star -->
		{#if canBookmark}
			<button
				type="button"
				onclick={toggleBookmark}
				class="shrink-0 transition-colors {bookmarkId ? 'text-yellow-400' : 'text-neutral-500 hover:text-neutral-300'}"
				title={bookmarkId ? 'Remove bookmark' : 'Bookmark this page'}
			>
				<Star size={14} fill={bookmarkId ? 'currentColor' : 'none'} />
			</button>
		{/if}
	</div>
</form>
