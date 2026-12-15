<script module lang="ts">
  import type { PortModel } from "$lib/schema";

  export interface VfsNodeData extends Record<string, unknown> {
    nodeId: string;
    kind: string;
    label: string;
    category: "source" | "operator";
    portModel: PortModel;
    summary: string;
    writable: boolean;
    exclusiveOwner: string | null;
    issueHighlighted: boolean;
  }
</script>

<script lang="ts">
  import { Handle, Position, type NodeProps } from "@xyflow/svelte";
  import { Lock } from "@lucide/svelte";
  import NodeKindIcon from "$lib/components/NodeKindIcon.svelte";
  import { cn } from "$lib/utils";

  let { data, selected }: NodeProps = $props();
  const d = $derived(data as VfsNodeData);
  const isSource = $derived(d.category === "source");
</script>

<div
  class={cn(
    "relative min-w-[200px] max-w-[248px] rounded-xl border bg-card text-card-foreground shadow-sm transition-shadow",
    selected && "ring-2 ring-ring shadow-md",
    d.issueHighlighted && "border-destructive ring-2 ring-destructive/50",
    !selected && !d.issueHighlighted && "border-border hover:border-foreground/30",
  )}
>
  <!-- Category top stripe -->
  <div
    class={cn(
      "flex items-center justify-between gap-2 rounded-t-[11px] border-b border-border/70 px-3 py-1.5",
      isSource
        ? "bg-emerald-500/10 text-emerald-800 dark:text-emerald-300"
        : "bg-indigo-500/10 text-indigo-800 dark:text-indigo-300",
    )}
  >
    <div class="flex min-w-0 items-center gap-1.5">
      <NodeKindIcon kind={d.kind} class="h-3.5 w-3.5" />
      <span class="truncate font-mono text-xs font-semibold text-foreground">{d.nodeId}</span>
    </div>
    <span class="shrink-0 text-[10px] font-medium opacity-80">{d.label}</span>
  </div>

  <!-- Body -->
  <div class="px-3 py-2 text-[11px]">
    <div class="flex items-center justify-between gap-2">
      <div
        class={cn(
          "min-w-0 truncate text-muted-foreground",
          (d.kind === "local" || d.kind === "sub_tree") && "font-mono text-[10.5px]",
        )}
        title={d.summary}
      >
        {d.summary}
      </div>
      {#if d.writable && d.kind === "local"}
        <span
          class="shrink-0 rounded bg-emerald-500/15 px-1.5 py-0.5 text-[9.5px] font-semibold leading-none text-emerald-700 dark:text-emerald-300"
        >
          RW
        </span>
      {/if}
    </div>
    {#if d.portModel === "overlay"}
      <div class="mt-2 space-y-1.5 border-t border-border/60 pt-2 text-[10px]">
        <div class="relative flex h-4 items-center gap-1.5 text-muted-foreground">
          <Handle
            type="target"
            position={Position.Left}
            id="layers"
            style="left: -13px; top: 50%;"
            class="!bg-indigo-500"
          />
          <span class="h-1.5 w-1.5 rounded-full bg-indigo-500"></span>
          <span>layers</span>
        </div>
        <div class="relative flex h-4 items-center gap-1.5 text-amber-600 dark:text-amber-400">
          <Handle
            type="target"
            position={Position.Left}
            id="upper"
            style="left: -13px; top: 50%;"
            class="!bg-amber-500"
          />
          <span class="h-1.5 w-1.5 rounded-full bg-amber-500"></span>
          <span>upper (exclusive)</span>
        </div>
      </div>
    {/if}
    {#if d.exclusiveOwner}
      <div class="mt-1.5 inline-flex items-center gap-1 rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground">
        <Lock class="h-2.5 w-2.5" />
        Owned by <span class="font-mono">{d.exclusiveOwner}</span>
      </div>
    {/if}
  </div>

  <!-- Input Handles -->
  {#if d.portModel === "single"}
    <Handle
      type="target"
      position={Position.Left}
      id="input"
      class="!bg-indigo-500"
    />
  {:else if d.portModel === "combine"}
    <Handle
      type="target"
      position={Position.Left}
      id="mounts"
      class="!bg-indigo-500"
    />
  {/if}

  <!-- VFS Output Handle (all Nodes output a VFS) -->
  <Handle
    type="source"
    position={Position.Right}
    id="vfs"
    class={isSource ? "!bg-emerald-500" : "!bg-indigo-500"}
  />
</div>
