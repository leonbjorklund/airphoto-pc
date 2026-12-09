<script lang="ts">
  let { step, via }: { step: number | null; via: 'usb' | 'wifi' | null } = $props();

  let paired = $state(false);
  let last: number | null = null;
  $effect(() => {
    if (last === 3 && step === null) {
      paired = true;
      setTimeout(() => (paired = false), 2000);
    }
    last = step;
  });
</script>

<svg class:absent={step === 1} width="34" height="60" viewBox="0 0 34 60" aria-hidden="true">
  {#if step || via === 'usb'}
    <!-- The phone body covers the plug's top edge. -->
    <path class="cable" class:spare={!step} d="M12.75 59.25h8.5v4a2 2 0 0 1-2 2h-4.5a2 2 0 0 1-2-2zM17 65.25v5" />
    {#if !step}
      <path class="ink" pathLength="1" d="M12.75 60.75v2.5a2 2 0 0 0 2 2H17v5" />
      <path class="ink" pathLength="1" d="M21.25 60.75v2.5a2 2 0 0 1-2 2H17v5" />
    {/if}
  {/if}
  <!-- Center a gap in the dashed outline above the camera island. -->
  <rect x=".75" y=".75" width="32.5" height="58.5" rx="7" pathLength="46" />
  <path d="M14 6.75h6" />
  {#if step === 2}
    <circle class="dot" cx="17" cy="30" r="2" />
    <circle cx="17" cy="30" r="5.25" />
  {/if}
  <!-- Keep both mounted for the crossfade after pairing. -->
  <circle class="spinner" class:shown={step === 3} cx="17" cy="30" r="5.25" />
  <path class="check" class:shown={paired} d="m13 30.5 3 2.5 5-6" />
</svg>

<style>
  svg {
    width: auto;
    height: 56px;
    overflow: visible;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linecap: round;
    stroke-linejoin: round;

    @container (width < 38rem) {
      height: var(--space-48);
    }
  }

  .absent {
    color: var(--color-text-secondary);
  }

  .absent rect {
    stroke-dasharray: 1;
    stroke-dashoffset: 1;
  }

  .cable {
    stroke: var(--color-text-secondary);
    transition: translate var(--transition-duration-200) var(--transition-timing-function-slide);
  }

  .absent .cable {
    translate: 0 4px;
  }

  .spare {
    stroke: var(--color-border-input-hover);
  }

  .ink {
    stroke: var(--color-text-secondary);
    stroke-dasharray: 1 3;
    stroke-dashoffset: -1.2;
    transition: stroke-dashoffset var(--animation-duration-880) var(--transition-timing-function-slide);

    @starting-style {
      stroke-dashoffset: 0;
    }
  }

  .dot {
    fill: currentColor;
    stroke: none;
  }

  .spinner,
  .check {
    transform-origin: 17px 30px;
    transition: var(--transition-duration-150) var(--transition-timing-function);
    transition-property: opacity, scale, filter;

    &:not(.shown) {
      opacity: 0;
      scale: var(--scale-swap);
      filter: blur(var(--blur-swap));
    }
  }

  .spinner {
    stroke-dasharray: 23 99;
    animation: spin var(--animation-duration-880) linear infinite;

    &.shown {
      transition: none;
    }

    &:not(.shown) {
      animation-play-state: paused;
    }
  }
</style>
