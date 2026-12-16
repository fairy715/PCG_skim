<!-- The mascot waving once when mail goes out. Inlined rather than an <img>:
     a one-shot animation in an image plays once per page, so the second send
     would show a dog that no longer waves. Inline, it starts afresh each time
     it mounts, and it honours reduced motion on its own. -->
<script lang="ts">
  import sent from "../assets/shiba/sent.svg?raw";

  let { size = 18 }: { size?: number } = $props();
</script>

<span class="shiba-sent" style:width="{size}px" style:height="{size}px" aria-hidden="true">
  {@html sent}
</span>

<style>
  .shiba-sent {
    display: inline-flex;
    flex-shrink: 0;
  }
  .shiba-sent :global(svg) {
    width: 100%;
    height: 100%;
  }
</style>
