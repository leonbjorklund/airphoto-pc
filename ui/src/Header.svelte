<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import type { Snippet } from "svelte";

  let { children }: { children: Snippet } = $props();
  const appWindow = getCurrentWindow();
  let hoverable = $state(true);

  function dismiss(action: "minimize" | "close") {
    // WebView2 can keep :hover while the window is hidden or minimized.
    hoverable = false;
    return appWindow[action]();
  }
</script>

<header data-tauri-drag-region="deep" class:hoverable>
  <span>AirPhoto PC</span>
  {@render children()}
  <button aria-label="Minimize" onpointermove={() => (hoverable = true)} onclick={() => dismiss("minimize")}>
    <svg aria-hidden="true" width="10" height="10" viewBox="0 0 16 16" fill="currentColor">
      <path d="M0.8 7.2H15.2A0.8 0.8 0 0 1 15.2 8.8H0.8A0.8 0.8 0 0 1 0.8 7.2Z" />
    </svg>
  </button>
  <button class="close" aria-label="Close" onpointermove={() => (hoverable = true)} onclick={() => dismiss("close")}>
    <svg aria-hidden="true" width="10" height="10" viewBox="0 0 16 16" fill="currentColor">
      <path
        d="M8 9.133L1.367 15.766C1.211 15.922 1.023 16 0.805 16C0.576 16 0.384 15.923 0.23 15.77C0.077 15.616 0 15.424 0 15.195C0 14.977 0.078 14.789 0.234 14.633L6.867 8L0.234 1.367C0.078 1.211 0 1.021 0 0.797C0 0.688 0.021 0.583 0.063 0.484C0.104 0.385 0.161 0.301 0.234 0.23C0.307 0.16 0.393 0.104 0.492 0.063C0.591 0.021 0.695 0 0.805 0C1.023 0 1.211 0.078 1.367 0.234L8 6.867L14.633 0.234C14.789 0.078 14.979 0 15.203 0C15.313 0 15.415 0.021 15.512 0.063C15.608 0.104 15.693 0.161 15.766 0.234C15.839 0.307 15.896 0.392 15.938 0.488C15.979 0.585 16 0.688 16 0.797C16 1.021 15.922 1.211 15.766 1.367L9.133 8L15.766 14.633C15.922 14.789 16 14.977 16 15.195C16 15.305 15.979 15.409 15.938 15.508C15.896 15.607 15.84 15.693 15.77 15.766C15.699 15.839 15.615 15.896 15.516 15.938C15.417 15.979 15.313 16 15.203 16C14.979 16 14.789 15.922 14.633 15.766Z"
      />
    </svg>
  </button>
</header>

<style>
  header {
    display: flex;
    height: 2rem;
    border-block-end: 1px solid color-mix(in oklab, var(--color-border), transparent);
    background: var(--color-bg-surface);
  }

  span {
    flex: 1;
    align-self: center;
    padding-inline: var(--space-16);
    color: var(--color-text-secondary);
    font-size: var(--font-size-12);
  }

  button {
    display: grid;
    place-items: center;
    width: 2.25rem;
    outline-offset: -2px;
    cursor: default;
  }

  .hoverable button:hover {
    background-color: var(--color-bg-control-hover);
  }

  .hoverable button.close:hover {
    background-color: var(--color-danger);
    color: var(--color-text-on-danger);
  }

  /* Puts the line on whole pixels. */
  [aria-label="Minimize"] svg {
    translate: 0 0.5px;
  }
</style>
