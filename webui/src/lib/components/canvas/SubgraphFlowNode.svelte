<script module lang="ts">
  export interface SubgraphNodeData extends Record<string, unknown> {
    nodeId: string;
    subgraphId: string;
    inputs: string[];
    innerNodeCount: number;
    promotedCount: number;
    hasError: boolean;
    errorText: string | null;
    onEnterSubgraph?: (subgraphId: string) => void;
  }
</script>

<script lang="ts">
  import { Handle, Position, type NodeProps } from "@xyflow/svelte";
  import { AlertCircle, ArrowUpRight, Box } from "@lucide/svelte";
  import { cn } from "$lib/utils";

  let { data, selected }: NodeProps = $props();
  const d = $derived(data as SubgraphNodeData);

  function handleEnter(e: MouseEvent) {
    e.stopPropagation();
    if (d.subgraphId) {
      d.onEnterSubgraph?.(d.subgraphId);
    }
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  ondblclick={handleEnter}
  class={cn(
    "relative min-w-[220px] max-w-[268px] rounded-xl border-2 bg-card text-card-foreground shadow-sm transition-shadow",
    selected && "ring-2 ring-ring shadow-md",
    d.hasError && "border-destructive ring-2 ring-destructive/50",
    !d.hasError && "border-violet-500/55 hover:border-violet-500/85",
  )}
>
  <!-- Subgraph Header -->
  <div class="flex items-center justify-between gap-2 rounded-t-[10px] border-b border-border/70 bg-violet-500/14 px-3 py-1.5 text-violet-800 dark:text-violet-300">
    <div class="flex min-w-0 items-center gap-1.5">
      <Box class="h-3.5 w-3.5 shrink-0" />
      <span class="truncate font-mono text-xs font-semibold text-foreground">{d.nodeId}</span>
    </div>
    <button
      type="button"
      onclick={handleEnter}
      title="Open subgraph (or double-click)"
      class="nodrag nopan inline-flex shrink-0 items-center gap-0.5 rounded px-1.5 py-0.5 text-[10px] font-medium hover:bg-violet-500/20 cursor-pointer"
    >
      Edit
      <ArrowUpRight class="h-3 w-3" />
    </button>
  </div>

  <!-- Body -->
  <div class="px-3 py-2 text-[11px]">
    <div class="flex items-center justify-between gap-2 text-muted-foreground">
      <span class="truncate font-mono text-[11px]">{d.subgraphId || "unbound"}</span>
      <span class="shrink-0 text-[10px]">
        {d.innerNodeCount} node{d.innerNodeCount === 1 ? "" : "s"}
        {#if d.promotedCount > 0}
          · {d.promotedCount} param{d.promotedCount === 1 ? "" : "s"}
        {/if}
      </span>
    </div>

    {#if d.inputs.length > 0}
      <div class="mt-2 space-y-1.5 border-t border-border/60 pt-2 text-[10px]">
        {#each d.inputs as port (port)}
          <div class="relative flex h-4 items-center gap-1.5 text-muted-foreground">
            <Handle
              type="target"
              position={Position.Left}
              id={`port:${port}`}
              style="left: -17px; top: 50%;"
              class="!bg-violet-500"
            />
            <span class="h-1.5 w-1.5 rounded-full bg-violet-500"></span>
            <span class="font-mono">{port}</span>
          </div>
        {/each}
      </div>
    {/if}

    {#if d.hasError && d.errorText}
      <div class="mt-1.5 flex items-start gap-1 rounded bg-destructive/10 px-1.5 py-1 text-[10px] text-destructive">
        <AlertCircle class="mt-0.5 h-3 w-3 shrink-0" />
        <span class="line-clamp-2">{d.errorText}</span>
      </div>
    {/if}
  </div>

  <!-- Output Handle -->
  <Handle
    type="source"
    position={Position.Right}
    id="vfs"
    class="!bg-violet-500"
  />
</div>
