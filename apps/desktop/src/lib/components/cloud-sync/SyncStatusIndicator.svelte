<script lang="ts">
	import { Tooltip } from '$lib/components/common'
	import Icon from '$lib/components/common/Icon.svelte'
	import { syncPhase, isSyncAvailable, isSignedIn, syncStatus, syncErrorMessageKey } from '$shared/stores/cloudSync'
	import { translate } from '$shared/i18n'
	import Avatar from './Avatar.svelte'

	type Props = {
		onclick?: () => void
	}

	let { onclick }: Props = $props()

	const tooltipText = $derived.by(() => {
		switch ($syncPhase) {
			case 'idle':
				return $translate('cloudSync.status.idle')
			case 'syncing':
				return $translate('cloudSync.status.syncing')
			case 'offline':
				return $translate('cloudSync.status.offline')
			case 'error':
				return $translate(syncErrorMessageKey($syncStatus.last_error_kind))
			case 'signedout':
				return $translate('cloudSync.status.signedOut')
			default:
				return ''
		}
	})

	const dotClass = $derived.by(() => {
		switch ($syncPhase) {
			case 'syncing':
				return 'bg-brand-primary animate-pulse'
			case 'offline':
				return 'bg-warning'
			case 'error':
				return 'bg-danger'
			default:
				return 'bg-success'
		}
	})
</script>

{#if $isSyncAvailable}
	<Tooltip text={tooltipText} position="bottom" delay={250}>
		<button
			type="button"
			class="flex h-8 w-8 items-center justify-center rounded-md transition-colors hover:cursor-pointer hover:bg-surface-2"
			aria-label={tooltipText}
			{onclick}
		>
			{#if $isSignedIn}
				<span class="relative">
					<Avatar
						photoUrl={$syncStatus.photo_url}
						name={$syncStatus.display_name}
						email={$syncStatus.email}
						size={26}
					/>
					<span class="absolute -right-0.5 -bottom-0.5 h-2.5 w-2.5 rounded-full border-2 border-surface-1 {dotClass}"
					></span>
				</span>
			{:else}
				<Icon name="cloud-off" class="h-[18px] w-[18px] text-text-primary" />
			{/if}
		</button>
	</Tooltip>
{/if}
