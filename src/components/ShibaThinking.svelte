<!-- The mascot while something is under way: the one waiting indicator shared
     by the AI, sync, sending and updates. The motion lives inside the SVG;
     when the system asks for reduced motion the still frame is shown instead
     (an SVG loaded as an image does not see that setting itself). -->
<script lang="ts">
  import fetching from "../assets/shiba/fetching.svg";
  import fetchingStill from "../assets/shiba/fetching-still.svg";
  import thinking from "../assets/shiba/thinking.svg";
  import thinkingStill from "../assets/shiba/thinking-still.svg";

  let {
    size = 18,
    gap = 6,
    kind = "busy",
  }: {
    size?: number;
    /** The space before the text it sits in front of. */
    gap?: number;
    /** "ai" is the AI at work and carries the violet spark, which is reserved
     *  for AI; anything else (sync, sending, updates) is "busy". */
    kind?: "ai" | "busy";
  } = $props();

  const moving = $derived(kind === "ai" ? thinking : fetching);
  const still = $derived(kind === "ai" ? thinkingStill : fetchingStill);
</script>

<picture class="shiba" style:margin-right="{gap}px">
  <source media="(prefers-reduced-motion: reduce)" srcset={still} />
  <img src={moving} alt="" width={size} height={size} />
</picture>

<style>
  .shiba {
    display: inline-flex;
    vertical-align: -0.3em;
    flex-shrink: 0;
  }
  .shiba img {
    display: block;
  }
</style>
