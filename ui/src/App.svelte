<script module lang="ts">
  export interface View {
    step: number | null;
    iphone: string | null;
    offer: { name: string; token: string; via: "usb" | "wifi"; connecting: boolean } | null;
    via: "usb" | "wifi" | null;
    status: string;
    activity: string | null;
    syncing: { count: string | null; idle: boolean } | null;
    incoming: boolean;
    remove_existing: string | null;
    moving: string | null;
    folder: string;
    thumbs: Thumb[];
    clipboard: boolean;
    notifications: boolean;
    copy_existing: boolean;
  }

  interface Thumb {
    name: string;
    v: string;
    jpeg: boolean;
  }
</script>

<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
  import { tick } from "svelte";
  import Header from "./Header.svelte";
  import Icon from "./Icon.svelte";
  import Phone from "./Phone.svelte";

  let {
    thumbSrc = (slot, { v, jpeg }) => `http://thumb.localhost/${slot}?v=${encodeURIComponent(v)}&jpeg=${jpeg}`,
  }: { thumbSrc?: (slot: number, thumb: Thumb) => string } = $props();

  const steps = ["Plug in iPhone", "Tap Trust"];
  const settings = [
    { name: "clipboard", label: "Copy newest photo to clipboard", icon: "copy" },
    { name: "notifications", label: "Notification on new photo", icon: "bell" },
    { name: "copy_existing", label: "Sync previous photos", icon: "sync" },
  ] as const;
  type SettingName = (typeof settings)[number]["name"];

  let view = $state.raw<View>();
  let requestedPrevious = $state<boolean>();
  let failed = $state<Record<string, boolean>>({});
  let confirming = $state(false);
  let copied = $state<Thumb>();
  let copiedTimer = 0;
  let copyRequest = 0;

  async function copy(slot: number, thumb: Thumb) {
    const request = ++copyRequest;
    clearTimeout(copiedTimer);
    copied = undefined;
    const didCopy = await invoke<boolean>("copy_photo", { slot, v: thumb.v });
    if (!didCopy || request !== copyRequest) return;
    copied = thumb;
    copiedTimer = window.setTimeout(() => (copied = undefined), 2000);
  }

  function forget() {
    confirming = true;
    return invoke("forget_iphone").finally(() => (confirming = false));
  }

  // Replacing a loaded preview with the final HEIC can cause a visible flicker.
  function loadThumbnail(src: string) {
    return (image: HTMLImageElement) => {
      if (!image.complete || !image.naturalWidth) image.src = src;
    };
  }

  function sendSetting(name: SettingName, on: boolean) {
    invoke("set_setting", { name, on }).catch(() => {
      if (name === "copy_existing") requestedPrevious = undefined;
    });
  }

  function changeSetting(name: SettingName, input: HTMLInputElement, current: boolean) {
    const previousPhotos = name === "copy_existing";
    if (!previousPhotos || requestedPrevious === undefined) sendSetting(name, input.checked);
    if (previousPhotos) requestedPrevious = input.checked;
    else input.checked = current;
  }

  function show(next: View) {
    // A changed value acknowledges the last request, even if the user toggled again.
    if (requestedPrevious !== undefined && next.copy_existing !== view?.copy_existing) {
      if (next.copy_existing === requestedPrevious) requestedPrevious = undefined;
      else sendSetting("copy_existing", requestedPrevious);
    }
    if (next.folder !== view?.folder || JSON.stringify(next.thumbs) !== JSON.stringify(view?.thumbs)) {
      failed = {};
    }
    view = next;
  }

  async function initialize() {
    // A view event can arrive before get_view replies.
    await listen<View>("view", ({ payload }) => show(payload));
    const initial = await invoke<View>("get_view");
    if (!view) show(initial);

    // The settings error alone is shorter than the minimum window height.
    if (!view?.folder) return;
    await tick();
    const app = document.getElementById("app")!;
    app.style.height = "max-content";
    const height = Math.ceil(app.getBoundingClientRect().height);
    app.style.height = "";
    await getCurrentWindow().setSize(new LogicalSize(innerWidth, height));
  }

  initialize();
</script>

{#snippet activity(text: string)}
  <p id="activity">
    {#each text.split(/(?<=\\)/) as part}{part}<wbr />{/each}
  </p>
{/snippet}

{#snippet thumbnail(src: string, name?: string)}
  {#if !failed[src]}
    <img {@attach loadThumbnail(src)} alt={name ?? ""} onerror={() => (failed[src] = true)} />
  {:else if name !== undefined}
    <Icon name="image" />
  {/if}
{/snippet}

<Header>
  {#if view?.iphone != null}
    <!-- Svelte's button types omit interestfor. -->
    <button
      class="forget"
      aria-label="Forget this iPhone"
      disabled={confirming}
      onclick={forget}
      {...{ interestfor: "forget-tip" }}
    >
      <Icon name="unlink" />
    </button>
    <div id="forget-tip" popover="hint" role="tooltip">Forget this iPhone</div>
    <div class="divider"></div>
  {/if}
</Header>
<main>
  <!-- An empty folder means settings failed to load and the sync engine is stopped. -->
  {#if view?.folder}
    {@const photoSlots = view.incoming ? 2 : 3}
    {@const folderThumb = view.thumbs[photoSlots]}
    {@const usbOffer = view.offer?.via === "usb" ? view.offer : null}
    <section class="iphone">
      <Phone step={usbOffer ? (usbOffer.connecting ? 3 : 2) : view.step} via={view.via} />
      <div>
        {#if view.iphone !== null && !view.offer}
          <p id="iphone" title={view.iphone}>{view.iphone}</p>
        {/if}
        {#if view.step === null}
          <p id="status">
            <span>Connected</span>
            <span>·</span>
            {#if view.status}
              <Icon name="spinner" />
              <span class="visually-hidden">{view.status}</span>
            {:else}
              {view.via === null ? "Idle" : "Ready"}
            {/if}
          </p>
        {:else if !usbOffer}
          <ol id="steps" aria-label={view.step > steps.length ? view.status : undefined}>
            {#each steps as step, index}
              {@const current = view.step === index + 1}
              <li id={current ? "status" : undefined} aria-current={current ? "step" : undefined}>
                {#if index + 1 < view.step}
                  <Icon name="check" />
                {:else}
                  <span aria-hidden="true">{current ? "●" : "○"}</span>
                {/if}
                {current ? view.status : step}
              </li>
            {/each}
          </ol>
        {/if}
        {#if view.offer}
          {#key view.offer.token}
            {@const { name, token, via, connecting } = view.offer}
            {@const action = connecting ? "Connecting" : via === "usb" ? "Connect" : "Connect via Wi-Fi"}
            <button
              class="connect-offer"
              title={name}
              disabled={connecting}
              aria-label={`${action} to ${name}`}
              onclick={() => invoke("connect_iphone", { token })}
            >
              {action}
              <bdi>{name}</bdi>
            </button>
          {/key}
        {/if}
        {#if view.activity !== null}
          {@render activity(view.activity)}
        {/if}
      </div>
    </section>
    <section class="photos">
      <div id="thumbs">
        {#if view.incoming}
          <div class="incoming" role="img" aria-label="Saving a new photo"></div>
        {/if}
        {#each view.thumbs.slice(0, photoSlots) as thumb, slot (view.folder + "\\" + thumb.name)}
          {@const { name, v } = thumb}
          <div class="photo">
            <button class="open" aria-label={name} onclick={() => invoke("open_photo", { slot, v })}>
              {@render thumbnail(thumbSrc(slot, thumb), name)}
            </button>
            <button
              class="copy"
              aria-label="Copy photo"
              title="Copy photo"
              data-copied={(copied?.name === name && copied.v === v) || undefined}
              onclick={() => copy(slot, thumb)}
            >
              <Icon name="copy" />
              <Icon name="check" />
            </button>
          </div>
        {/each}
        {#each { length: photoSlots - view.thumbs.length }}
          <div></div>
        {/each}
        <button
          class="folder-tile"
          aria-label="Open folder"
          title="Open folder"
          onclick={() => invoke("open_folder")}
        >
          {#if folderThumb}
            {#key view.folder + "\\" + folderThumb.name}
              {@render thumbnail(thumbSrc(photoSlots, folderThumb))}
            {/key}
          {/if}
          <span><Icon name="folder" /></span>
        </button>
      </div>
      <span class="visually-hidden" role="status">{copied ? "Copied" : ""}</span>
      <button id="folder" title="Change folder" onclick={() => invoke("choose_folder")}>
        <span class="path">{view.folder}</span>
        {#if view.moving !== null}
          <span id="moving">{view.moving}</span>
        {/if}
        <Icon name="folder-edit" />
      </button>
    </section>
    {#each settings as { name, label, icon }}
      {@const previousPhotos = name === "copy_existing"}
      {@const current = view[name]}
      <div class="setting">
        <label for={name}>
          <Icon name={icon} />
          {label}
        </label>
        <input
          type="checkbox"
          role="switch"
          class="switch"
          id={name}
          checked={previousPhotos ? requestedPrevious ?? current : current}
          onchange={(event) => changeSetting(name, event.currentTarget, current)}
        />
        {#if previousPhotos}
          {@const progress = requestedPrevious === undefined ? view.syncing : null}
          {@const waiting = requestedPrevious === true && view.via === null}
          {#if progress || waiting}
            <span class="beside">
              {#if progress && !progress.idle}
                <Icon name="spinner" />
                <span>{progress.count ?? "Checking…"}</span>
              {:else}
                <span>{progress?.count ? `Idle • ${progress.count}` : "Waiting for iPhone"}</span>
              {/if}
            </span>
          {:else if requestedPrevious === undefined && view.remove_existing !== null}
            <span class="beside ask">
              <span title={view.remove_existing}>{view.remove_existing}</span>
              <button
                class="remove"
                title="Move them to the Recycle Bin"
                onclick={() => invoke("remove_existing", { remove: true })}
              >
                Remove
              </button>
              <button onclick={() => invoke("remove_existing", { remove: false })}>Keep</button>
            </span>
          {/if}
        {/if}
      </div>
    {/each}
  {:else if view?.activity}
    {@render activity(view.activity)}
  {/if}
</main>

<style>
  main {
    --section-gap: var(--space-24);
    display: grid;
    grid-template-columns: minmax(0, 1fr) 22.90625rem;
    grid-auto-rows: max-content;
    align-content: safe center;
    column-gap: var(--section-gap);
    overflow: auto;
    /* Cap the content at its default window width. */
    padding: var(--space-28) max(var(--space-28), 50% - 18rem) var(--space-24);
    text-wrap: balance;
  }

  section {
    margin-block-end: var(--section-gap);
  }

  .setting,
  main > #activity {
    grid-column: 1 / -1;
  }

  main > #activity {
    justify-self: center;
  }

  .iphone {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    align-items: center;
    gap: var(--space-12);
  }

  .forget {
    display: grid;
    flex: none;
    place-items: center;
    align-self: center;
    width: var(--space-24);
    height: var(--space-24);
    border-radius: var(--space-4);
    color: var(--color-text-secondary);
    interest-delay: var(--interest-delay-250) var(--interest-delay-150);

    &:hover {
      background: var(--color-bg-control-hover);
      color: var(--color-text-primary);
    }
  }

  #forget-tip {
    position-area: block-end;
    margin-block: var(--space-2);
    padding: var(--space-4) var(--space-8);
    border: 1px solid var(--color-border);
    border-radius: var(--radius);
    background: var(--color-bg-surface);
    color: var(--color-text-primary);
    font-size: var(--font-size-12);
    transition: var(--transition-duration-150) var(--transition-timing-function) allow-discrete;
    transition-property: opacity, scale, display, overlay;

    &:not(:popover-open) {
      opacity: 0;
      scale: var(--scale-raised);
    }

    @starting-style {
      opacity: 0;
      scale: var(--scale-raised);
    }
  }

  .divider {
    align-self: center;
    height: var(--space-16);
    margin-inline-start: var(--space-8);
    border-inline-start: 1px solid var(--color-border);
  }

  p#status {
    --icon-size: var(--space-14);
    display: flex;
    align-items: center;
    gap: var(--space-4);
    white-space: nowrap;
    color: var(--color-text-secondary);

    > :first-child {
      color: var(--color-text-primary);
    }
  }

  #iphone,
  .connect-offer bdi,
  .path,
  .beside span {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  #iphone {
    font-size: var(--font-size-16);
    font-weight: var(--font-weight-semibold);
  }

  .connect-offer {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    max-width: 100%;
    padding: var(--space-4) var(--space-6);

    bdi {
      color: var(--color-text-secondary);
    }
  }

  ol + .connect-offer {
    margin-block-start: var(--space-12);
  }

  li {
    display: grid;
    grid-template-columns: var(--space-8) 1fr;
    align-items: baseline;
    column-gap: var(--space-8);
    color: var(--color-text-secondary);

    > :global(svg) {
      --icon-size: var(--space-12);
      place-self: center;
    }

    span {
      justify-self: end;
      font: var(--font-size-12) "Segoe UI Symbol", sans-serif;
    }

    &[aria-current] {
      color: inherit;
      font-weight: var(--font-weight-medium);
    }
  }

  #activity {
    color: var(--color-text-secondary);
    font-size: var(--font-size-13);
    line-height: var(--space-20);
    overflow-wrap: anywhere;
    user-select: text;

    .iphone & {
      margin-block-start: var(--space-4);
    }

    ol + & {
      padding-inline-start: var(--space-16);
    }
  }

  .photos {
    align-self: start;
    overflow: hidden;
    border: 1px solid var(--color-border);
    border-radius: var(--radius);
  }

  #thumbs {
    display: flex;
    gap: var(--space-8);
    padding: var(--space-6);

    > * {
      display: grid;
      flex: 1;
      aspect-ratio: 3 / 4;
      overflow: hidden;
      border-radius: var(--space-4);
      background: var(--color-bg-control);
      color: var(--color-text-secondary);

      > * {
        grid-area: 1 / 1;
      }
    }

    .photo:hover,
    .folder-tile:hover {
      background: var(--color-bg-control-hover);
    }
  }

  .incoming::after {
    content: "";
    background: linear-gradient(100deg, transparent 20%, var(--color-bg-control-hover), transparent 80%);
    translate: -100% 0;
    animation: shimmer 1.4s ease-in-out infinite;
  }

  @keyframes shimmer {
    to {
      translate: 100% 0;
    }
  }

  .photo:hover img {
    filter: brightness(0.8);
  }

  .open,
  .copy,
  .folder-tile span {
    display: grid;
    place-items: center;
  }

  .open {
    /* The tile clips an external focus ring. */
    outline-offset: -2px;
  }

  .photo,
  .folder-tile,
  .copy,
  .connect-offer,
  .beside button {
    transition: scale var(--transition-duration-150) var(--transition-timing-function);
  }

  .photo:has(.open:active),
  .folder-tile:active,
  .copy:active,
  .connect-offer:active,
  .beside button:active {
    scale: var(--scale-pressed);
  }

  .copy {
    --icon-size: var(--space-14);
    place-self: start end;
    width: var(--space-24);
    height: var(--space-24);
    margin: var(--space-2);
    border-radius: var(--space-6);
    opacity: 0;

    .photo:hover &,
    &:focus-visible,
    &[data-copied] {
      opacity: 1;
    }

    &:is(:hover, [data-copied]) {
      background: var(--copy-highlight, var(--color-bg-control));
    }

    .photo:has(img) & {
      --copy-highlight: color-mix(in oklab, var(--color-bg-overlay), transparent);
      color: var(--color-text-on-photo);
      filter: drop-shadow(0 0 2px var(--color-bg-overlay));
    }

    > :global(svg) {
      grid-area: 1 / 1;
      transition: var(--transition-duration-150) var(--transition-timing-function);
      transition-property: opacity, scale, filter;
    }

    &[data-copied] > :global(svg:first-child),
    &:not([data-copied]) > :global(svg:last-child) {
      opacity: 0;
      scale: var(--scale-swap);
      filter: blur(var(--blur-swap));
    }
  }

  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }

  .folder-tile {
    img + span {
      background: var(--color-bg-photo-dim);

      :global(svg) {
        color: var(--color-folder-on-photo);
      }
    }

    &:hover img + span {
      background: var(--color-bg-photo-dim-hover);
    }

    @media (forced-colors: active) {
      img {
        display: none;
      }
    }
  }

  img {
    width: 100%;
    height: 100%;
    /* Tall images would otherwise stretch the thumbnail row. */
    min-height: 0;
    object-fit: cover;
    -webkit-user-drag: none;
  }

  #folder {
    display: flex;
    align-items: center;
    gap: var(--space-8);
    width: 100%;
    min-height: var(--space-28);
    padding-inline: var(--space-12);
    border-block-start: 1px solid var(--color-border);
    outline-offset: -2px;
    background: var(--color-bg-surface);
    color: var(--color-text-secondary);
    font-size: var(--font-size-12);

    &:hover {
      background: var(--color-bg-surface-hover);
      color: var(--color-text-primary);
    }
  }

  .path {
    flex: 1;
    text-align: start;
  }

  #moving {
    flex: none;
    white-space: nowrap;
  }

  .setting,
  label,
  .beside {
    display: flex;
    align-items: center;
    column-gap: var(--space-12);
  }

  .setting {
    border-block-start: 1px solid var(--color-border);

    /* Keep the switch first in tab order. */
    input {
      order: 1;
    }
  }

  label {
    flex: 1 0 auto;
    min-height: 2.75rem;
    cursor: pointer;

    > :global(svg) {
      color: var(--color-text-secondary);
    }
  }

  label[for="copy_existing"] {
    flex-grow: 0;
    margin-inline-end: auto;
  }

  .connect-offer,
  .beside button {
    border: 1px solid var(--color-border-input);
    border-radius: calc(var(--radius) * 0.8);
    color: var(--color-text-primary);
    font-size: var(--font-size-12);
    font-weight: var(--font-weight-medium);

    &:hover {
      background: var(--color-bg-control);
    }
  }

  .beside {
    column-gap: var(--space-8);
    min-width: 0;
    color: var(--color-text-secondary);
    font-size: var(--font-size-13);

    button {
      flex: none;
      height: var(--space-24);
      padding-inline: var(--space-8);
    }

    .remove {
      border-color: transparent;
      background: var(--color-danger);
      color: var(--color-text-on-danger);

      &:hover {
        background: var(--color-danger-hover);
      }
    }
  }

  @container (width < 38rem) {
    main {
      --section-gap: var(--space-16);
      grid-template-columns: minmax(0, 1fr);
      /* Match the photo grid's width in a single column. */
      padding: var(--space-16) max(var(--space-28), 50% - 20.625rem / 2);
    }

    .setting {
      flex-wrap: wrap;
    }

    label {
      min-height: 2.25rem;
    }

    .ask {
      order: 2;
      flex-basis: 100%;
      padding-block-end: var(--space-12);
    }
  }
</style>
