<script module lang="ts">
  import type { SinkRuntime } from "$lib/api";

  export interface SinkNodeData extends Record<string, unknown> {
    sinkId: string;
    kind: string;
    label: string;
    configSummary: string;
    connected: boolean;
    runtime: SinkRuntime | null;
    issueHighlighted: boolean;
    busy: boolean;
    onStartSink?: (sinkId: string) => void;
    onStopSink?: (sinkId: string) => void;
  }
</script>

<script lang="ts">
  import { Handle, Position, type NodeProps } from "@xyflow/svelte";
  import {
    AlertCircle,
    Check,
    Copy,
    ExternalLink,
    Globe,
    HardDrive,
    Play,
    Square,
  } from "@lucide/svelte";
  import { cn, copyToClipboard } from "$lib/utils";

  let { data, selected }: NodeProps = $props();
  const d = $derived(data as SinkNodeData);
  const status = $derived(d.runtime?.status ?? "stopped");
  const isRunning = $derived(status === "running");
  const isRuntimeFailed = $derived(status === "failed");
  const endpoint = $derived(d.runtime?.endpoint ?? null);
  const isHttp = $derived(Boolean(endpoint?.startsWith("http://") || endpoint?.startsWith("https://")));

  let copied = $state(false);

  async function handleCopy(e: MouseEvent) {
    e.stopPropagation();
    if (!endpoint) return;
    if (await copyToClipboard(endpoint)) {
      copied = true;
      setTimeout(() => (copied = false), 1400);
    }
  }

  function handleToggle(e: MouseEvent) {
    e.stopPropagation();
    if (d.busy) return;
    if (isRunning) {
      d.onStopSink?.(d.sinkId);
    } else if (d.connected) {
      d.onStartSink?.(d.sinkId);
    }
  }
</script>

<div
  class={cn(
    "relative min-w-[260px] max-w-[300px] rounded-xl border-2 bg-card text-card-foreground shadow-sm transition-shadow",
    selected && "ring-2 ring-ring shadow-md",
    (isRuntimeFailed || d.issueHighlighted) && "border-destructive ring-2 ring-destructive/45",
    !isRuntimeFailed && !d.issueHighlighted && isRunning && "border-emerald-500/60",
    !isRuntimeFailed && !d.issueHighlighted && !isRunning && "border-amber-500/40 hover:border-amber-500/70",
  )}
>
  <!-- Mount Header -->
  <div
    class={cn(
      "flex items-center justify-between gap-2 rounded-t-[10px] border-b border-border/70 px-3 py-1.5",
      isRunning
        ? "bg-emerald-500/12 text-emerald-800 dark:text-emerald-300"
        : "bg-amber-500/12 text-amber-800 dark:text-amber-300",
    )}
  >
    <div class="flex min-w-0 items-center gap-1.5">
      {#if d.kind === "webdav"}
        <Globe class="h-3.5 w-3.5 shrink-0" />
      {:else}
        <HardDrive class="h-3.5 w-3.5 shrink-0" />
      {/if}
      <span class="truncate font-mono text-xs font-semibold text-foreground">{d.sinkId}</span>
    </div>
    <span class="shrink-0 text-[10px] font-medium uppercase tracking-wide opacity-80">
      Mount · {d.kind}
    </span>
  </div>

  <!-- Body: Live mount endpoint + controls -->
  <div class="space-y-2 px-3 py-2 text-[11px]">
    <div class="flex items-center justify-between gap-2">
      <div class="min-w-0 flex-1">
        {#if isRunning && endpoint}
          <div class="flex items-center gap-1.5">
            <span class="h-2 w-2 shrink-0 rounded-full bg-emerald-500"></span>
            <span class="truncate font-mono text-[11px] font-medium text-foreground" title={endpoint}>
              {endpoint}
            </span>
          </div>
        {:else if status === "unmounted"}
          <div class="flex items-center gap-1.5 text-amber-600 dark:text-amber-400">
            <span class="h-2 w-2 shrink-0 rounded-full bg-amber-500"></span>
            <span>Unmounted externally</span>
          </div>
        {:else if !d.connected}
          <div class="truncate text-[11px] italic text-muted-foreground" title={d.configSummary}>
            Connect a VFS node
          </div>
        {:else}
          <div class="truncate font-mono text-[11px] text-muted-foreground" title={d.configSummary}>
            {d.configSummary}
          </div>
        {/if}
      </div>

      <div class="nodrag nopan flex shrink-0 items-center gap-1">
        {#if isRunning && endpoint}
          <button
            type="button"
            onclick={handleCopy}
            title="Copy mount address"
            class="inline-flex h-6 w-6 items-center justify-center rounded-md border border-border bg-background text-muted-foreground transition-colors hover:bg-accent hover:text-foreground cursor-pointer"
          >
            {#if copied}
              <Check class="h-3 w-3 text-emerald-500" />
            {:else}
              <Copy class="h-3 w-3" />
            {/if}
          </button>
          {#if isHttp}
            <a
              href={endpoint}
              target="_blank"
              rel="noreferrer"
              onclick={(e) => e.stopPropagation()}
              title="Open in browser"
              class="inline-flex h-6 w-6 items-center justify-center rounded-md border border-border bg-background text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
            >
              <ExternalLink class="h-3 w-3" />
            </a>
          {/if}
        {/if}

        <button
          type="button"
          onclick={handleToggle}
          disabled={d.busy || (!isRunning && !d.connected)}
          title={isRunning
            ? "Unmount"
            : d.connected
              ? "Mount"
              : "Connect a VFS node before mounting"}
          class={cn(
            "inline-flex h-6 items-center gap-1 rounded-md px-2 text-[10px] font-medium transition-colors cursor-pointer disabled:cursor-not-allowed disabled:opacity-45",
            isRunning
              ? "bg-secondary text-secondary-foreground hover:bg-destructive hover:text-destructive-foreground"
              : "bg-primary text-primary-foreground hover:bg-primary/90",
          )}
        >
          {#if isRunning}
            <Square class="h-2.5 w-2.5 fill-current" />
            Stop
          {:else}
            <Play class="h-2.5 w-2.5 fill-current" />
            Mount
          {/if}
        </button>
      </div>
    </div>

    {#if isRuntimeFailed && d.runtime?.error}
      <div class="flex items-start gap-1 rounded bg-destructive/10 px-1.5 py-1 text-[10px] text-destructive">
        <AlertCircle class="mt-0.5 h-3 w-3 shrink-0" />
        <span class="line-clamp-2">{d.runtime.error}</span>
      </div>
    {/if}
  </div>

  <!-- Terminal Mount: ONLY left input handle (`root`), NEVER an output handle -->
  <Handle
    type="target"
    position={Position.Left}
    id="root"
    class={isRunning ? "!bg-emerald-500" : "!bg-amber-500"}
  />
</div>
