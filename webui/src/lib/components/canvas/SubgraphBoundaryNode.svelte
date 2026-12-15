<script module lang="ts">
  export interface BoundaryNodeData extends Record<string, unknown> {
    role: "inputs" | "output";
    ports: string[];
    outputTarget?: string;
    onAddPort?: () => void;
    onRemovePort?: (port: string) => void;
  }
</script>

<script lang="ts">
  import { Handle, Position, type NodeProps } from "@xyflow/svelte";
  import { LogIn, LogOut, Plus, X } from "@lucide/svelte";

  let { data }: NodeProps = $props();
  const d = $derived(data as BoundaryNodeData);
</script>

{#if d.role === "inputs"}
  <div class="min-w-[164px] rounded-xl border-2 border-dashed border-violet-500/50 bg-card/95 text-card-foreground shadow-sm">
    <div class="flex items-center justify-between gap-2 rounded-t-[10px] border-b border-border/60 bg-violet-500/10 px-2.5 py-1.5 text-violet-700 dark:text-violet-300">
      <div class="flex items-center gap-1.5 text-xs font-semibold">
        <LogIn class="h-3.5 w-3.5" />
        Inputs
      </div>
      <button
        type="button"
        onclick={(e) => {
          e.stopPropagation();
          d.onAddPort?.();
        }}
        title="Add input port"
        class="nodrag nopan inline-flex h-5 w-5 items-center justify-center rounded hover:bg-violet-500/20 cursor-pointer"
      >
        <Plus class="h-3 w-3" />
      </button>
    </div>

    <div class="space-y-1.5 px-2.5 py-2 text-[11px]">
      {#each d.ports as port (port)}
        <div class="relative flex h-5 items-center justify-between gap-2">
          <span class="truncate font-mono text-foreground">${port}</span>
          <button
            type="button"
            onclick={(e) => {
              e.stopPropagation();
              d.onRemovePort?.(port);
            }}
            title={`Remove input '${port}'`}
            class="nodrag nopan rounded p-0.5 text-muted-foreground hover:text-destructive cursor-pointer"
          >
            <X class="h-3 w-3" />
          </button>
          <Handle
            type="source"
            position={Position.Right}
            id={`in:${port}`}
            style="right: -15px; top: 50%;"
            class="!bg-violet-500"
          />
        </div>
      {/each}
      {#if d.ports.length === 0}
        <div class="text-[10px] text-muted-foreground">No input ports</div>
      {/if}
    </div>
  </div>
{:else}
  <div class="min-w-[152px] rounded-xl border-2 border-dashed border-violet-500/50 bg-card/95 text-card-foreground shadow-sm">
    <div class="flex items-center gap-1.5 rounded-t-[10px] border-b border-border/60 bg-violet-500/10 px-2.5 py-1.5 text-xs font-semibold text-violet-700 dark:text-violet-300">
      <LogOut class="h-3.5 w-3.5" />
      Output
    </div>
    <div class="relative flex items-center px-3 py-2.5 text-[11px]">
      <Handle
        type="target"
        position={Position.Left}
        id="out"
        class="!bg-violet-500"
      />
      <span class="truncate font-mono text-muted-foreground">
        {d.outputTarget || "Connect VFS node"}
      </span>
    </div>
  </div>
{/if}
