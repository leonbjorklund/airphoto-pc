<script lang="ts">
  const paths = {
    copy: "M11.25 9h7.5A2.25 2.25 0 0 1 21 11.25v7.5A2.25 2.25 0 0 1 18.75 21h-7.5A2.25 2.25 0 0 1 9 18.75v-7.5A2.25 2.25 0 0 1 11.25 9zM15 9V5.25A2.25 2.25 0 0 0 12.75 3h-7.5A2.25 2.25 0 0 0 3 5.25v7.5A2.25 2.25 0 0 0 5.25 15H9",
    check: "m4 12 6 5 10-12",
    bell: "M10.268 21a2 2 0 0 0 3.464 0M3.262 15.326A1 1 0 0 0 4 17h16a1 1 0 0 0 .74-1.673C19.41 13.956 18 12.499 18 8A6 6 0 0 0 6 8c0 4.499-1.411 5.956-2.738 7.326",
    sync: "M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8M21 3v5h-5M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16M8 16H3v5",
    image: "M3.75 4.75h12.5a1 1 0 0 1 1 1v8.5a1 1 0 0 1-1 1H3.75a1 1 0 0 1-1-1v-8.5a1 1 0 0 1 1-1zM2.75 12.25l3.5-3.5 3.5 3.5 2.5-2.5 4.75 4.25",
    folder: "M2.75 5.75a1.5 1.5 0 0 1 1.5-1.5h3.1l1.9 2h6.5a1.5 1.5 0 0 1 1.5 1.5v6.5a1.5 1.5 0 0 1-1.5 1.5H4.25a1.5 1.5 0 0 1-1.5-1.5z",
    "folder-edit": "M2 11.5V5a2 2 0 0 1 2-2h3.9c.7 0 1.3.3 1.7.9l.8 1.2c.4.6 1 .9 1.7.9H20a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2h-9.5M11.378 13.626a1 1 0 1 0-3.004-3.004l-5.01 5.012a2 2 0 0 0-.506.854l-.837 2.87a.5.5 0 0 0 .62.62l2.87-.837a2 2 0 0 0 .854-.506z",
    unlink: "m8 13-2 2a3.5 3.5 0 0 0 5 5l2-2m3-7 2-2a3.5 3.5 0 0 0-5-5l-2 2M4 8h3V5m13 11h-3v3",
  };

  let { name }: { name: keyof typeof paths | "spinner" } = $props();
</script>

{#if name === "image" || name === "folder"}
  {@const size = name === "image" ? 20 : 28}
  <svg width={size} height={size} viewBox="0 0 20 20" aria-hidden="true">
    <path d={paths[name]} />
  </svg>
{:else if name === "unlink"}
  <svg class="unlink" width="14" height="14" viewBox="0 0 24 24" aria-hidden="true">
    <path d={paths[name]} />
  </svg>
{:else}
  <svg class="icon" class:spinner={name === "spinner"} viewBox="0 0 24 24" aria-hidden="true">
    {#if name === "spinner"}
      <circle cx="12" cy="12" r="9.5" />
    {:else}
      <path d={paths[name]} />
    {/if}
  </svg>
{/if}

<style>
  path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linejoin: round;
  }

  .icon {
    flex: none;
    width: var(--icon-size, var(--space-16));
    height: var(--icon-size, var(--space-16));
  }

  .icon path,
  .unlink path {
    stroke-linecap: round;
    vector-effect: non-scaling-stroke;
  }

  .unlink path {
    stroke-width: 1px;
  }

  .spinner {
    animation: spin var(--animation-duration-880) linear infinite;
    mask-image: radial-gradient(
        5.21% 5.21% at 62.23% 12.35%,
        rgb(0 0 0) calc(100% - 0.3px),
        transparent calc(100% + 0.3px)
      ),
      conic-gradient(
        from 18deg,
        transparent 20%,
        rgb(0 0 0 / 44%) 40%,
        rgb(0 0 0 / 75%) 60%,
        rgb(0 0 0 / 94%) 80%,
        rgb(0 0 0)
      );

    circle {
      fill: none;
      stroke: currentColor;
      stroke-width: 1.67px;
      vector-effect: non-scaling-stroke;
    }
  }
</style>
