<script lang="ts">
  import type { Component } from "svelte";
  import { cn } from "$lib/utils";

  export type ContextMenuItem =
    | { type: "separator" }
    | { type: "label"; label: string }
    | {
        type?: "item";
        id: string;
        label: string;
        shortcut?: string;
        icon?: Component<{ class?: string }>;
        destructive?: boolean;
        disabled?: boolean;
        onSelect: () => void;
      };

  interface Props {
    open: boolean;
    x: number;
    y: number;
    items: ContextMenuItem[];
    onClose: () => void;
  }

  let { open, x, y, items, onClose }: Props = $props();

  let menuEl: HTMLDivElement | null = $state(null);
  let clampedX = $state(0);
  let clampedY = $state(0);
  let highlightIdx = $state(-1);

  const actionableIndices = $derived(
    items
      .map((it, i) => ({ it, i }))
      .filter(({ it }) => (it.type === undefined || it.type === "item") && !it.disabled)
      .map(({ i }) => i),
  );

  $effect(() => {
    if (!open) {
      highlightIdx = -1;
      return;
    }
    const pad = 8;
    const estW = menuEl?.offsetWidth || 216;
    const estH = menuEl?.offsetHeight || Math.min(360, items.length * 30 + 16);
    clampedX = Math.max(pad, Math.min(x, window.innerWidth - estW - pad));
    clampedY = Math.max(pad, Math.min(y, window.innerHeight - estH - pad));
    highlightIdx = -1;

    queueMicrotask(() => {
      if (!menuEl) return;
      const rect = menuEl.getBoundingClientRect();
      clampedX = Math.max(pad, Math.min(x, window.innerWidth - rect.width - pad));
      clampedY = Math.max(pad, Math.min(y, window.innerHeight - rect.height - pad));
    });
  });

  $effect(() => {
    if (!open) return;

    const onPointerDown = (e: PointerEvent) => {
      if (menuEl && menuEl.contains(e.target as Node)) return;
      onClose();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
        return;
      }
      if (actionableIndices.length === 0) return;
      if (e.key === "ArrowDown") {
        e.preventDefault();
        e.stopPropagation();
        const curPos = actionableIndices.indexOf(highlightIdx);
        highlightIdx = actionableIndices[(curPos + 1) % actionableIndices.length];
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        e.stopPropagation();
        const curPos = actionableIndices.indexOf(highlightIdx);
        highlightIdx =
          actionableIndices[(curPos - 1 + actionableIndices.length) % actionableIndices.length];
      } else if (e.key === "Enter" && highlightIdx >= 0) {
        e.preventDefault();
        e.stopPropagation();
        const chosen = items[highlightIdx];
        if (chosen && (chosen.type === undefined || chosen.type === "item") && !chosen.disabled) {
          onClose();
          chosen.onSelect();
        }
      }
    };
    const onResize = () => onClose();

    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("resize", onResize);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("resize", onResize);
    };
  });
</script>

{#if open && items.length > 0}
  <div
    bind:this={menuEl}
    role="menu"
    tabindex="-1"
    oncontextmenu={(e) => e.preventDefault()}
    style={`left: ${clampedX}px; top: ${clampedY}px;`}
    class="fixed z-50 min-w-52 max-w-68 rounded-lg border border-border bg-popover p-1 text-popover-foreground shadow-xl outline-none select-none"
  >
    {#each items as item, idx (item.type === "separator" ? `sep-${idx}` : item.type === "label" ? `lbl-${idx}-${item.label}` : item.id)}
      {#if item.type === "separator"}
        <div class="my-1 h-px bg-border"></div>
      {:else if item.type === "label"}
        <div class="truncate px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
          {item.label}
        </div>
      {:else}
        {@const Icon = item.icon}
        <button
          type="button"
          role="menuitem"
          disabled={item.disabled}
          onmouseenter={() => !item.disabled && (highlightIdx = idx)}
          onclick={() => {
            if (item.disabled) return;
            onClose();
            item.onSelect();
          }}
          class={cn(
            "flex w-full items-center justify-between gap-3 rounded-sm px-2 py-1.5 text-left text-xs outline-none transition-colors",
            item.disabled
              ? "cursor-not-allowed opacity-45"
              : item.destructive
                ? cn(
                    "cursor-pointer text-destructive",
                    highlightIdx === idx ? "bg-destructive/12" : "hover:bg-destructive/12",
                  )
                : cn(
                    "cursor-pointer text-popover-foreground",
                    highlightIdx === idx ? "bg-accent" : "hover:bg-accent",
                  ),
          )}
        >
          <span class="flex min-w-0 items-center gap-2">
            {#if Icon}
              <Icon
                class={cn(
                  "h-3.5 w-3.5 shrink-0",
                  item.destructive ? "text-destructive" : "text-muted-foreground",
                )}
              />
            {/if}
            <span class="truncate">{item.label}</span>
          </span>
          {#if item.shortcut}
            <span class="shrink-0 font-mono text-[10px] text-muted-foreground">
              {item.shortcut}
            </span>
          {/if}
        </button>
      {/if}
    {/each}
  </div>
{/if}
