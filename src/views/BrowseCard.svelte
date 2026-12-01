<script>
  import MediaCard from "../components/MediaCard.svelte";

  let {
    item, sub, srcs, onOpen, onPlay, busyId = null,
    class: extraClass, circle, playIcon, playLabel,
  } = $props();
</script>

<MediaCard
  id={item.id}
  name={item.name}
  src={item.cover_url}
  srcs={srcs ?? undefined}
  class={extraClass}
  {sub}
  {circle}
  {onOpen}
  {onPlay}
  {playIcon}
  {playLabel}
  playDisabled={!!busyId}
  playBusy={busyId !== null && busyId === item.id}
/>
