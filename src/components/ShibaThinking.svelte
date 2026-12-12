<!-- The mascot tilting its head while something is under way: the one
     waiting indicator shared by the AI, sync, sending and updates. Pure CSS — no timers, and it stands still when
     the system asks for reduced motion. -->
<script lang="ts">
  import shiba from "../assets/shiba.svg";

  // `gap` is the space before the text it sits in front of.
  let { size = 18, gap = 6 }: { size?: number; gap?: number } = $props();
</script>

<img
  class="shiba"
  src={shiba}
  alt=""
  width={size}
  height={Math.round(size * 1.125)}
  style:margin-right="{gap}px"
/>

<style>
  .shiba {
    display: inline-block;
    vertical-align: -0.3em;
    flex-shrink: 0;
    transform-origin: 50% 90%;
    animation: ponder 1.6s ease-in-out infinite;
  }
  @keyframes ponder {
    0%,
    100% {
      transform: rotate(-7deg);
    }
    25% {
      transform: translateY(-1.5px) rotate(0deg);
    }
    50% {
      transform: rotate(7deg);
    }
    75% {
      transform: translateY(-1.5px) rotate(0deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .shiba {
      animation: none;
    }
  }
</style>
