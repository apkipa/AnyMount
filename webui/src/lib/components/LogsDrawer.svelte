<script lang="ts">
  import { Pause, Play, Search, Terminal, Trash2, X } from "@lucide/svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import Switch from "$lib/components/ui/Switch.svelte";
  import type { LogEntry } from "$lib/api";
  import { cn, formatTimeShort } from "$lib/utils";

  interface Props {
    open: boolean;
    logs: LogEntry[];
    paused: boolean;
    onClose: () => void;
    onTogglePause: () => void;
    onClear: () => void;
  }

  let { open, logs, paused, onClose, onTogglePause, onClear }: Props = $props();

  let levelFilter = $state<"all" | "warn" | "error">("all");
  let query = $state("");
  let showTarget = $state(false);
  let height = $state(240);
  let listEl: HTMLDivElement | null = $state(null);

  const filtered = $derived.by(() => {
    const q = query.trim().toLowerCase();
    return logs.filter((e) => {
      const lv = e.level.toUpperCase();
      if (levelFilter === "error" && lv !== "ERROR") return false;
      if (levelFilter === "warn" && lv !== "WARN" && lv !== "ERROR") return false;
      if (q && !e.message.toLowerCase().includes(q) && !e.target.toLowerCase().includes(q)) {
        return false;
      }
      return true;
    });
  });

  $effect(() => {
    const _len = filtered.length;
    if (open && !paused && listEl) {
      queueMicrotask(() => {
        if (listEl) listEl.scrollTop = listEl.scrollHeight;
      });
    }
  });

  function startResize(e: PointerEvent) {
    e.preventDefault();
    document.body.style.userSelect = "none";
    document.body.style.cursor = "row-resize";
    const startY = e.clientY;
    const startH = height;
    const onMove = (ev: PointerEvent) => {
      const next = Math.max(140, Math.min(window.innerHeight * 0.65, startH + (startY - ev.clientY)));
      height = Math.round(next);
    };
    const onUp = () => {
      document.body.style.userSelect = "";
      document.body.style.cursor = "";
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
  }

  function levelColor(level: string): string {
    switch (level.toUpperCase()) {
      case "ERROR":
        return "text-destructive";
      case "WARN":
        return "text-amber-600 dark:text-amber-400";
      case "DEBUG":
      case "TRACE":
        return "text-muted-foreground";
      default:
        return "text-emerald-600 dark:text-emerald-400";
    }
  }
</script>

{#if open}
  <section
    class="flex shrink-0 flex-col border-t border-border bg-card"
    style={`height: ${height}px;`}
  >
    <!-- Resize handle -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      onpointerdown={startResize}
      class="h-1 w-full cursor-row-resize bg-transparent transition-colors hover:bg-ring/50"
    ></div>

    <!-- Header -->
    <div class="flex h-9 shrink-0 items-center justify-between gap-2 border-b border-border px-3">
      <div class="flex items-center gap-2">
        <Terminal class="h-3.5 w-3.5 text-muted-foreground" />
        <span class="text-xs font-semibold text-foreground">Logs</span>
        <div class="flex items-center rounded-md bg-muted p-0.5 text-[11px]">
          {#each [["all", "All"], ["warn", "Warn+"], ["error", "Error"]] as const as [val, label]}
            <button
              type="button"
              onclick={() => (levelFilter = val)}
              class={cn(
                "rounded px-2 py-0.5 font-medium transition-colors cursor-pointer",
                levelFilter === val
                  ? "bg-background text-foreground shadow-2xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              {label}
            </button>
          {/each}
        </div>
        <div class="relative w-44">
          <Search class="pointer-events-none absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-muted-foreground" />
          <Input bind:value={query} placeholder="Filter messages..." class="h-6 pl-6 text-[11px]" />
        </div>
      </div>

      <div class="flex items-center gap-2">
        <label class="hidden items-center gap-1.5 text-[11px] text-muted-foreground sm:inline-flex cursor-pointer">
          <Switch bind:checked={showTarget} />
          Module
        </label>
        <Button variant="ghost" size="icon-xs" onclick={onTogglePause} title={paused ? "Resume stream" : "Pause stream"}>
          {#if paused}
            <Play class="h-3.5 w-3.5" />
          {:else}
            <Pause class="h-3.5 w-3.5" />
          {/if}
        </Button>
        <Button variant="ghost" size="icon-xs" onclick={onClear} title="Clear log view">
          <Trash2 class="h-3.5 w-3.5" />
        </Button>
        <Button variant="ghost" size="icon-xs" onclick={onClose} title="Close logs">
          <X class="h-3.5 w-3.5" />
        </Button>
      </div>
    </div>

    <!-- Log lines -->
    <div bind:this={listEl} class="min-h-0 flex-1 overflow-y-auto px-3 py-1.5 font-mono text-[11px] leading-relaxed">
      {#each filtered as entry (entry.seq)}
        <div class="flex gap-2 rounded px-1 py-0.5 hover:bg-accent/50">
          <span class="shrink-0 text-muted-foreground/75">{formatTimeShort(entry.ts_ms)}</span>
          <span class={cn("w-11 shrink-0 font-semibold uppercase", levelColor(entry.level))}>
            {entry.level}
          </span>
          {#if showTarget}
            <span class="max-w-48 shrink-0 truncate text-muted-foreground">{entry.target}</span>
          {/if}
          <span class="min-w-0 flex-1 break-all text-foreground">{entry.message}</span>
        </div>
      {/each}
      {#if filtered.length === 0}
        <div class="py-8 text-center font-sans text-xs text-muted-foreground">
          No log entries match the current filter.
        </div>
      {/if}
    </div>
  </section>
{/if}
