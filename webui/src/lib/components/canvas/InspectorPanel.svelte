<script lang="ts">
  import { toast } from "svelte-sonner";
  import {
    ArrowDown,
    ArrowUp,
    ArrowUpRight,
    Check,
    Copy,
    ExternalLink,
    FolderSearch,
    LogOut,
    PackageOpen,
    Pin,
    Play,
    Plus,
    RefreshCw,
    Square,
    Trash2,
    X,
  } from "@lucide/svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import Switch from "$lib/components/ui/Switch.svelte";
  import Select from "$lib/components/ui/Select.svelte";
  import Badge from "$lib/components/ui/Badge.svelte";
  import NodeKindIcon from "$lib/components/NodeKindIcon.svelte";
  import {
    api,
    type GraphDoc,
    type GraphNodeSummary,
    type GraphStatsResponse,
    type NodeMetric,
    type SinkRuntime,
  } from "$lib/api";
  import {
    cloneDoc,
    formatMetricValue,
    generateUniqueId,
    getNodeInputs,
    getNodeMeta,
    renameNodeInScope,
    renameSinkInDoc,
  } from "$lib/schema";
  import { cn, copyToClipboard } from "$lib/utils";

  interface Props {
    active: boolean;
    graphName: string;
    doc: GraphDoc;
    subgraphId: string | null;
    selectedFlowId: string;
    nodeSummary: GraphNodeSummary | null;
    sinksRuntime: SinkRuntime[];
    exclusiveNodes: Record<string, string>;
    busy: boolean;
    onChangeDoc: (next: GraphDoc) => void;
    onSelectId: (flowId: string | null) => void;
    onDelete: (flowId: string) => void;
    onStartSink: (sinkId: string) => void;
    onStopSink: (sinkId: string) => void;
    onOpenInCommander: (nodeId: string, upstreamId: string | null) => void;
    onEnterSubgraph: (sgDefId: string) => void;
    onUnpackSubgraph: (instId: string) => void;
  }

  let {
    active,
    graphName,
    doc,
    subgraphId,
    selectedFlowId,
    nodeSummary,
    sinksRuntime,
    exclusiveNodes,
    busy,
    onChangeDoc,
    onSelectId,
    onDelete,
    onStartSink,
    onStopSink,
    onOpenInCommander,
    onEnterSubgraph,
    onUnpackSubgraph,
  }: Props = $props();

  const isSink = $derived(!subgraphId && selectedFlowId.startsWith("sink:"));
  const itemId = $derived(isSink ? selectedFlowId.slice(5) : selectedFlowId);
  const scopeNodes = $derived(
    subgraphId ? (doc.subgraphs?.[subgraphId]?.nodes ?? {}) : doc.nodes,
  );
  const enclosingSubgraph = $derived(
    subgraphId ? (doc.subgraphs?.[subgraphId] ?? null) : null,
  );
  const nodeSpec = $derived(!isSink ? scopeNodes[itemId] : undefined);
  const sinkSpec = $derived(isSink ? doc.sinks[itemId] : undefined);
  const isSubgraphInst = $derived(nodeSpec?.kind === "subgraph");
  const instDefId = $derived(
    isSubgraphInst ? String(nodeSpec?.params.subgraph ?? "") : "",
  );
  const instDef = $derived(
    instDefId ? (doc.subgraphs?.[instDefId] ?? null) : null,
  );
  const meta = $derived(
    nodeSpec ? getNodeMeta(nodeSpec.kind) : sinkSpec ? getNodeMeta(sinkSpec.kind) : null,
  );
  let liveStats = $state<GraphStatsResponse | null>(null);
  let refreshingStats = $state(false);
  let statsReqSeq = 0;

  const sinkRt = $derived(
    isSink ? (sinksRuntime.find((s) => s.id === itemId) ?? null) : null,
  );
  const liveNodeSummary = $derived(!isSink && !subgraphId ? nodeSummary : null);
  const liveNodeMetrics = $derived.by(() => {
    if (isSink || subgraphId) return [];
    const fromStats = liveStats?.nodes.find((n) => n.id === itemId)?.metrics;
    return fromStats ?? nodeSummary?.metrics ?? [];
  });
  const liveSinkMetrics = $derived.by(() => {
    if (!isSink || sinkRt?.status !== "running") return [];
    const fromStats = liveStats?.sinks.find((s) => s.id === itemId)?.metrics;
    return fromStats ?? sinkRt?.metrics ?? [];
  });
  const sinkConnected = $derived(
    Boolean(isSink && sinkSpec?.root && scopeNodes[sinkSpec.root]),
  );

  async function refreshStats(targetGraph = graphName) {
    if (!targetGraph || subgraphId) return;
    const seq = ++statsReqSeq;
    refreshingStats = true;
    try {
      const next = await api.graphStats(targetGraph);
      if (seq === statsReqSeq) {
        liveStats = next;
      }
    } catch {
      // Ignore transient errors while graph is unsaved or daemon disconnected.
    } finally {
      if (seq === statsReqSeq) {
        refreshingStats = false;
      }
    }
  }

  // Only poll/fetch lightweight `/stats` when inspecting a running sink or stateful node.
  const hasLiveTelemetry = $derived(
    !subgraphId &&
      Boolean(graphName) &&
      (isSink ? sinkRt?.status === "running" : (nodeSummary?.metrics?.length ?? 0) > 0),
  );

  $effect(() => {
    const g = graphName;
    const _sel = selectedFlowId;
    const enabled = active && hasLiveTelemetry;
    statsReqSeq += 1;
    refreshingStats = false;
    liveStats = null;
    if (!enabled) return;
    refreshStats(g);
    const id = setInterval(() => refreshStats(g), 3000);
    return () => {
      statsReqSeq += 1;
      clearInterval(id);
    };
  });

  let renameDraft = $state("");
  let copiedEp = $state(false);
  let newMountPrefix = $state("/mount");
  let newMountTarget = $state("");
  let listDrafts = $state<Record<string, string>>({});
  let promotedDrafts = $state<Record<string, string>>({});

  $effect(() => {
    renameDraft = itemId;
  });

  // Reset local string drafts when switching selected node/subgraph
  $effect(() => {
    const _key = `${subgraphId ?? ""}::${selectedFlowId}`;
    listDrafts = {};
    promotedDrafts = {};
  });

  const allScopeNodeIds = $derived(Object.keys(scopeNodes));
  const candidateUpstreamOptions = $derived.by(() => {
    const opts: { value: string; label: string }[] = [];
    if (enclosingSubgraph) {
      for (const port of enclosingSubgraph.inputs) {
        opts.push({ value: `$${port}`, label: `$${port} (Subgraph input)` });
      }
    }
    for (const id of allScopeNodeIds) {
      if (id !== itemId) {
        opts.push({ value: id, label: id });
      }
    }
    return opts;
  });

  function commitRename() {
    const clean = renameDraft.trim();
    if (!clean) {
      renameDraft = itemId;
      return;
    }
    if (clean === itemId) return;
    if (!/^[a-zA-Z0-9_-]+$/.test(clean)) {
      toast.error("ID may only contain letters, digits, '-' and '_'");
      renameDraft = itemId;
      return;
    }
    if (isSink) {
      if (doc.sinks[clean]) {
        toast.error(`Mount ID '${clean}' already exists`);
        renameDraft = itemId;
        return;
      }
      onChangeDoc(renameSinkInDoc(doc, itemId, clean));
      onSelectId(`sink:${clean}`);
    } else {
      if (scopeNodes[clean]) {
        toast.error(`Node ID '${clean}' already exists`);
        renameDraft = itemId;
        return;
      }
      onChangeDoc(renameNodeInScope(doc, subgraphId, itemId, clean));
      onSelectId(clean);
    }
  }

  function mutateTargetParams(fn: (params: Record<string, unknown>) => void) {
    const next = cloneDoc(doc);
    const params = isSink
      ? next.sinks[itemId]?.params
      : subgraphId
        ? next.subgraphs[subgraphId]?.nodes[itemId]?.params
        : next.nodes[itemId]?.params;
    if (!params) return;
    fn(params);
    onChangeDoc(next);
  }

  function setParam(key: string, value: unknown) {
    mutateTargetParams((params) => {
      if (
        value === undefined ||
        value === null ||
        value === "" ||
        (Array.isArray(value) && value.length === 0)
      ) {
        delete params[key];
      } else {
        params[key] = value;
      }
    });
  }

  function setSubgraphPortBinding(port: string, target: string) {
    mutateTargetParams((params) => {
      const inputs: Record<string, string> =
        params.inputs && typeof params.inputs === "object"
          ? { ...(params.inputs as Record<string, string>) }
          : {};
      if (!target) delete inputs[port];
      else inputs[port] = target;
      params.inputs = inputs;
    });
  }

  function setSubgraphPromotedValue(paramName: string, rawVal: string, currentDefault: unknown) {
    mutateTargetParams((params) => {
      const overrides: Record<string, unknown> =
        params.params && typeof params.params === "object"
          ? { ...(params.params as Record<string, unknown>) }
          : {};
      if (rawVal === "") {
        delete overrides[paramName];
      } else if (Array.isArray(currentDefault)) {
        const items = rawVal
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        if (items.length === 0) delete overrides[paramName];
        else overrides[paramName] = items;
      } else if (typeof currentDefault === "boolean") {
        overrides[paramName] = rawVal === "true";
      } else if (typeof currentDefault === "number") {
        const n = Number(rawVal);
        overrides[paramName] = Number.isNaN(n) ? rawVal : n;
      } else {
        overrides[paramName] = rawVal;
      }
      if (Object.keys(overrides).length === 0) {
        delete params.params;
      } else {
        params.params = overrides;
      }
    });
  }

  function formatPromotedValue(val: unknown): string {
    if (val === undefined) return "";
    return Array.isArray(val) ? val.join(", ") : String(val);
  }

  function findPromotedName(fieldKey: string): string | null {
    if (!enclosingSubgraph) return null;
    const target = `${itemId}.${fieldKey}`;
    for (const [pName, ps] of Object.entries(enclosingSubgraph.params)) {
      if (ps.target === target) return pName;
    }
    return null;
  }

  function togglePromoteField(fieldKey: string, currentVal: unknown) {
    if (!subgraphId) return;
    const next = cloneDoc(doc);
    const def = next.subgraphs[subgraphId];
    if (!def) return;
    const existing = findPromotedName(fieldKey);
    if (existing) {
      delete def.params[existing];
    } else {
      const pName = generateUniqueId(fieldKey, def.params);
      def.params[pName] = {
        target: `${itemId}.${fieldKey}`,
        ...(currentVal !== undefined ? { default: currentVal } : {}),
      };
    }
    onChangeDoc(next);
  }

  function setAsSubgraphOutput() {
    if (!subgraphId) return;
    const next = cloneDoc(doc);
    if (next.subgraphs[subgraphId]) {
      next.subgraphs[subgraphId].output = itemId;
      onChangeDoc(next);
    }
  }

  function setSinkRoot(rootId: string) {
    const next = cloneDoc(doc);
    if (!next.sinks[itemId]) return;
    next.sinks[itemId].root = rootId;
    onChangeDoc(next);
  }

  function moveOverlayLayer(idx: number, delta: number) {
    if (!nodeSpec) return;
    const layers = Array.isArray(nodeSpec.params.layers)
      ? [...(nodeSpec.params.layers as string[])]
      : [];
    const targetIdx = idx + delta;
    if (targetIdx < 0 || targetIdx >= layers.length) return;
    [layers[idx], layers[targetIdx]] = [layers[targetIdx], layers[idx]];
    setParam("layers", layers);
  }

  function removeOverlayLayer(idx: number) {
    if (!nodeSpec) return;
    const layers = Array.isArray(nodeSpec.params.layers)
      ? [...(nodeSpec.params.layers as string[])]
      : [];
    layers.splice(idx, 1);
    mutateTargetParams((params) => {
      params.layers = layers;
    });
  }

  function addOverlayLayer(targetId: string) {
    if (!nodeSpec || !targetId) return;
    const layers = Array.isArray(nodeSpec.params.layers)
      ? [...(nodeSpec.params.layers as string[])]
      : [];
    if (!layers.includes(targetId)) {
      layers.push(targetId);
      mutateTargetParams((params) => {
        params.layers = layers;
      });
    }
  }

  function updateCombineMount(oldPrefix: string, nextPrefix: string, nextTarget: string) {
    if (!nodeSpec) return;
    mutateTargetParams((params) => {
      const mounts: Record<string, string> =
        params.mounts && typeof params.mounts === "object"
          ? { ...(params.mounts as Record<string, string>) }
          : {};
      delete mounts[oldPrefix];
      if (nextPrefix.trim() && nextTarget) {
        mounts[nextPrefix.trim()] = nextTarget;
      }
      params.mounts = mounts;
    });
  }

  function addCombineMount() {
    if (!nodeSpec || !newMountPrefix.trim() || !newMountTarget) return;
    mutateTargetParams((params) => {
      const mounts: Record<string, string> =
        params.mounts && typeof params.mounts === "object"
          ? { ...(params.mounts as Record<string, string>) }
          : {};
      mounts[newMountPrefix.trim()] = newMountTarget;
      params.mounts = mounts;
    });
    newMountPrefix = "/mount";
    newMountTarget = "";
  }

  async function copyEndpoint() {
    if (!sinkRt?.endpoint) return;
    if (await copyToClipboard(sinkRt.endpoint)) {
      copiedEp = true;
      setTimeout(() => (copiedEp = false), 1400);
    }
  }

  const primaryUpstream = $derived.by(() => {
    if (!nodeSpec) return null;
    const inputs = getNodeInputs(nodeSpec);
    const first = inputs[0]?.target ?? null;
    return first && !first.startsWith("$") ? first : null;
  });
</script>

{#snippet refreshStatsBtn()}
  <button
    type="button"
    onclick={() => refreshStats()}
    title="Refresh live metrics"
    class="inline-flex h-5 w-5 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground cursor-pointer"
  >
    <RefreshCw class={cn("h-3 w-3", refreshingStats && "animate-spin")} />
  </button>
{/snippet}

{#snippet metricsGrid(items: NodeMetric[])}
  <div class="grid grid-cols-2 gap-1.5">
    {#each items as m (m.key)}
      <div class="rounded border border-border/70 bg-muted/35 px-2 py-1" title={m.label}>
        <div class="truncate text-[10px] text-muted-foreground">{m.label}</div>
        <div class="truncate font-mono text-[11px] font-medium text-foreground">
          {formatMetricValue(m)}
        </div>
      </div>
    {/each}
  </div>
{/snippet}

{#if meta && (nodeSpec || sinkSpec)}
  <div class="flex min-h-0 flex-1 flex-col">
    <!-- Header -->
    <div class="flex items-center justify-between gap-2 border-b border-border px-3.5 py-2">
      <div class="min-w-0">
        <div class="flex items-center gap-1.5">
          <NodeKindIcon kind={meta.kind} colored class="h-3.5 w-3.5" />
          <Badge
            variant={isSink
              ? "warning"
              : meta.category === "source"
                ? "success"
                : "secondary"}
          >
            {isSink
              ? "Mount"
              : isSubgraphInst
                ? "Subgraph"
                : meta.category === "source"
                  ? "Source"
                  : "Operator"}
          </Badge>
          <span class="truncate text-xs font-semibold text-foreground">
            {isSubgraphInst ? instDefId || "Subgraph" : meta.label}
          </span>
        </div>
      </div>
      <Button
        variant="ghost"
        size="icon-xs"
        onclick={() => onDelete(selectedFlowId)}
        title="Delete selected item"
        class="text-muted-foreground hover:text-destructive"
      >
        <Trash2 class="h-3.5 w-3.5" />
      </Button>
    </div>

    <!-- Scrollable body -->
    <div class="min-h-0 flex-1 space-y-4 overflow-y-auto px-3.5 py-3.5">

      <!-- Subgraph Output Indicator when editing inside a Subgraph -->
      {#if enclosingSubgraph && !isSink}
        <div class="flex items-center justify-between rounded-lg border border-border bg-muted/40 px-2.5 py-2 text-xs">
          <span class="inline-flex items-center gap-1.5 text-muted-foreground">
            <LogOut class="h-3.5 w-3.5 text-violet-500" />
            Subgraph output
          </span>
          {#if enclosingSubgraph.output === itemId}
            <Badge variant="success">Active output</Badge>
          {:else}
            <Button variant="outline" size="xs" onclick={setAsSubgraphOutput}>
              Set as output
            </Button>
          {/if}
        </div>
      {/if}

      <!-- Subgraph Instance Actions -->
      {#if isSubgraphInst && instDef}
        <div class="grid grid-cols-2 gap-2">
          <Button
            size="sm"
            variant="secondary"
            onclick={() => onEnterSubgraph(instDefId)}
            class="text-violet-700 dark:text-violet-300"
          >
            <ArrowUpRight class="h-3.5 w-3.5" />
            Edit inside
          </Button>
          <Button
            size="sm"
            variant="outline"
            onclick={() => onUnpackSubgraph(itemId)}
          >
            <PackageOpen class="h-3.5 w-3.5" />
            Unpack
          </Button>
        </div>
      {/if}

      <!-- Live Mount Control Card (Sinks only) -->
      {#if isSink}
        <div class="space-y-2 rounded-lg border border-border bg-background/70 p-2.5">
          <div class="flex items-center justify-between gap-2">
            <span class="text-[11px] font-medium text-muted-foreground">Mount Status</span>
            <div class="flex items-center gap-1">
              {#if sinkRt?.status === "running"}
                {@render refreshStatsBtn()}
              {/if}
              <Badge
                variant={sinkRt?.status === "running"
                  ? "success"
                  : sinkRt?.status === "failed"
                    ? "destructive"
                    : sinkRt?.status === "unmounted"
                      ? "warning"
                      : "secondary"}
              >
                {sinkRt?.status ?? "stopped"}
              </Badge>
            </div>
          </div>
          {#if sinkRt?.endpoint}
            <div class="flex items-center gap-1.5">
              <code class="min-w-0 flex-1 truncate rounded bg-muted px-2 py-1 text-[11px]">
                {sinkRt.endpoint}
              </code>
              <Button variant="outline" size="icon-xs" onclick={copyEndpoint} title="Copy address">
                {#if copiedEp}
                  <Check class="h-3 w-3 text-emerald-500" />
                {:else}
                  <Copy class="h-3 w-3" />
                {/if}
              </Button>
              {#if sinkRt.endpoint.startsWith("http://") || sinkRt.endpoint.startsWith("https://")}
                <a
                  href={sinkRt.endpoint}
                  target="_blank"
                  rel="noreferrer"
                  class="inline-flex h-6 w-6 items-center justify-center rounded-md border border-input bg-background hover:bg-accent"
                  title="Open URL"
                >
                  <ExternalLink class="h-3 w-3" />
                </a>
              {/if}
            </div>
          {/if}
          {#if liveSinkMetrics.length > 0}
            <div class="pt-0.5">{@render metricsGrid(liveSinkMetrics)}</div>
          {/if}
          {#if sinkRt?.error}
            <p class="text-[11px] text-destructive">{sinkRt.error}</p>
          {/if}
          <div class="flex gap-2">
            {#if sinkRt?.status === "running"}
              <Button
                variant="outline"
                size="sm"
                class="w-full"
                disabled={busy}
                onclick={() => onStopSink(itemId)}
              >
                <Square class="h-3 w-3 fill-current" />
                Unmount
              </Button>
            {:else}
              <Button
                size="sm"
                class="w-full"
                disabled={busy || !sinkConnected}
                title={sinkConnected ? "Mount" : "Connect a VFS node (root) first"}
                onclick={() => onStartSink(itemId)}
              >
                <Play class="h-3 w-3 fill-current" />
                Mount
              </Button>
            {/if}
          </div>
          {#if sinkRt?.status !== "running" && !sinkConnected}
            <p class="text-[10.5px] text-muted-foreground">
              Connect a VFS node below or drag a wire into this mount before starting.
            </p>
          {/if}
        </div>
      {/if}

      <!-- Live Runtime Capabilities & Metrics Card (Root VFS Nodes) -->
      {#if !isSink && !subgraphId && (liveNodeSummary?.mutability || liveNodeMetrics.length > 0)}
        <div class="space-y-2 rounded-lg border border-border bg-background/70 p-2.5">
          <div class="flex items-center justify-between gap-2">
            <span class="text-[11px] font-medium text-muted-foreground">Runtime</span>
            <div class="flex items-center gap-1">
              {#if liveNodeSummary?.mutability}
                <Badge
                  variant={liveNodeSummary.mutability === "ReadWrite"
                    ? "success"
                    : liveNodeSummary.mutability === "Partial"
                      ? "warning"
                      : "secondary"}
                >
                  {liveNodeSummary.mutability}
                </Badge>
              {/if}
              {#if liveNodeSummary?.case_semantics}
                <Badge variant="outline" class="font-mono text-[10px]">
                  {liveNodeSummary.case_semantics === "CaseInsensitive" ? "CI" : "CS"}
                </Badge>
              {/if}
              {#if liveNodeMetrics.length > 0}
                {@render refreshStatsBtn()}
              {/if}
            </div>
          </div>
          {#if liveNodeMetrics.length > 0}
            {@render metricsGrid(liveNodeMetrics)}
          {/if}
        </div>
      {/if}

      <!-- Identifier -->
      <div class="space-y-1.5">
        <label for="inspector-id" class="text-[11px] font-medium text-muted-foreground">
          {isSink ? "Mount ID" : "Node ID"}
        </label>
        <Input
          id="inspector-id"
          bind:value={renameDraft}
          class="font-mono"
          onkeydown={(e) => e.key === "Enter" && commitRename()}
          onblur={commitRename}
        />
      </div>

      <!-- Subgraph Instance Port Bindings & Promoted Params -->
      {#if isSubgraphInst && nodeSpec && instDef}
        {#if instDef.inputs.length > 0}
          <div class="space-y-2.5">
            <span class="text-[11px] font-medium text-muted-foreground">Subgraph Inputs</span>
            {#each instDef.inputs as port (port)}
              {@const bound =
                nodeSpec.params.inputs && typeof nodeSpec.params.inputs === "object"
                  ? String((nodeSpec.params.inputs as Record<string, unknown>)[port] ?? "")
                  : ""}
              <div class="space-y-1">
                <span class="font-mono text-[11px] text-foreground">{port}</span>
                <Select
                  value={bound}
                  options={candidateUpstreamOptions}
                  placeholder={`Connect ${port}...`}
                  onValueChange={(v) => setSubgraphPortBinding(port, v)}
                />
              </div>
            {/each}
          </div>
        {/if}

        {#if Object.keys(instDef.params).length > 0}
          <div class="space-y-2.5">
            <span class="text-[11px] font-medium text-muted-foreground">Promoted Parameters</span>
            {#each Object.entries(instDef.params) as [pName, pSpec] (pName)}
              {@const overrides =
                nodeSpec.params.params && typeof nodeSpec.params.params === "object"
                  ? (nodeSpec.params.params as Record<string, unknown>)
                  : {}}
              {@const curVal = pName in overrides ? overrides[pName] : undefined}
              <div class="space-y-1">
                <div class="flex items-center justify-between gap-2">
                  <label for={`sgp-${pName}`} class="font-mono text-[11px] text-foreground">
                    {pName}
                  </label>
                  <span class="truncate font-mono text-[10px] text-muted-foreground">
                    → {pSpec.target}
                  </span>
                </div>
                <Input
                  id={`sgp-${pName}`}
                  value={pName in promotedDrafts ? promotedDrafts[pName] : formatPromotedValue(curVal)}
                  placeholder={
                    pSpec.default !== undefined ? formatPromotedValue(pSpec.default) : "Default"
                  }
                  class="font-mono"
                  oninput={(e) => {
                    const raw = e.currentTarget.value;
                    promotedDrafts = { ...promotedDrafts, [pName]: raw };
                    setSubgraphPromotedValue(pName, raw, pSpec.default);
                  }}
                  onblur={() => {
                    const next = { ...promotedDrafts };
                    delete next[pName];
                    promotedDrafts = next;
                  }}
                />
              </div>
            {/each}
          </div>
        {/if}
      {:else if isSink && sinkSpec}
        <div class="space-y-1.5">
          <span class="text-[11px] font-medium text-muted-foreground">Mounted VFS (root)</span>
          <Select
            value={sinkSpec.root}
            options={allScopeNodeIds.map((id) => ({ value: id, label: id }))}
            placeholder="Select VFS node..."
            onValueChange={setSinkRoot}
          />
        </div>
      {:else if nodeSpec && meta.portModel === "single"}
        <div class="space-y-1.5">
          <span class="text-[11px] font-medium text-muted-foreground">Input VFS</span>
          <Select
            value={typeof nodeSpec.params.input === "string" ? nodeSpec.params.input : ""}
            options={candidateUpstreamOptions}
            placeholder="Connect upstream node..."
            onValueChange={(v) => setParam("input", v)}
          />
        </div>
      {:else if nodeSpec && meta.portModel === "overlay"}
        {@const layers = Array.isArray(nodeSpec.params.layers)
          ? (nodeSpec.params.layers as string[])
          : []}
        <div class="space-y-2">
          <span class="text-[11px] font-medium text-muted-foreground">Lower layers (top → bottom)</span>
          <div class="space-y-1">
            {#each layers as layerId, idx (layerId + idx)}
              <div class="flex items-center gap-1 rounded-md border border-border bg-background px-2 py-1 text-xs">
                <span class="text-[10px] text-muted-foreground">#{idx + 1}</span>
                <span class="min-w-0 flex-1 truncate font-mono">{layerId}</span>
                <button
                  type="button"
                  onclick={() => moveOverlayLayer(idx, -1)}
                  disabled={idx === 0}
                  class="rounded p-0.5 text-muted-foreground hover:bg-accent disabled:opacity-30 cursor-pointer"
                >
                  <ArrowUp class="h-3 w-3" />
                </button>
                <button
                  type="button"
                  onclick={() => moveOverlayLayer(idx, 1)}
                  disabled={idx === layers.length - 1}
                  class="rounded p-0.5 text-muted-foreground hover:bg-accent disabled:opacity-30 cursor-pointer"
                >
                  <ArrowDown class="h-3 w-3" />
                </button>
                <button
                  type="button"
                  onclick={() => removeOverlayLayer(idx)}
                  class="rounded p-0.5 text-muted-foreground hover:text-destructive cursor-pointer"
                >
                  <X class="h-3 w-3" />
                </button>
              </div>
            {/each}
          </div>
          <Select
            value=""
            options={candidateUpstreamOptions
              .filter((o) => !layers.includes(o.value))
              .map((o) => ({ value: o.value, label: `+ Add layer: ${o.label}` }))}
            placeholder="+ Add lower layer..."
            onValueChange={addOverlayLayer}
          />
        </div>

        <div class="space-y-1.5">
          <span class="text-[11px] font-medium text-muted-foreground">Writable upper (exclusive)</span>
          <Select
            value={typeof nodeSpec.params.upper === "string" ? nodeSpec.params.upper : "__none__"}
            options={[
              { value: "__none__", label: "None (read-only union)" },
              ...candidateUpstreamOptions,
            ]}
            onValueChange={(v) => setParam("upper", v === "__none__" ? undefined : v)}
          />
        </div>
      {:else if nodeSpec && meta.portModel === "combine"}
        {@const mountsObj =
          nodeSpec.params.mounts && typeof nodeSpec.params.mounts === "object"
            ? (nodeSpec.params.mounts as Record<string, string>)
            : {}}
        <div class="space-y-2">
          <span class="text-[11px] font-medium text-muted-foreground">Subdirectory mounts</span>
          <div class="space-y-1.5">
            {#each Object.entries(mountsObj) as [prefix, target] (prefix)}
              <div class="flex items-center gap-1 rounded-md border border-border bg-background px-2 py-1 text-xs">
                <input
                  value={prefix}
                  onkeydown={(e) => {
                    if (e.key === "Enter") e.currentTarget.blur();
                  }}
                  onblur={(e) => updateCombineMount(prefix, e.currentTarget.value, target)}
                  class="w-24 bg-transparent font-mono text-xs outline-none"
                />
                <span class="text-muted-foreground">←</span>
                <span class="min-w-0 flex-1 truncate font-mono text-muted-foreground">{target}</span>
                <button
                  type="button"
                  onclick={() => updateCombineMount(prefix, "", "")}
                  class="rounded p-0.5 text-muted-foreground hover:text-destructive cursor-pointer"
                >
                  <X class="h-3 w-3" />
                </button>
              </div>
            {/each}
          </div>
          <div class="flex gap-1.5">
            <Input bind:value={newMountPrefix} placeholder="/path" class="w-24 font-mono" />
            <div class="min-w-0 flex-1">
              <Select
                bind:value={newMountTarget}
                options={candidateUpstreamOptions}
                placeholder="Node..."
              />
            </div>
            <Button size="icon" variant="outline" onclick={addCombineMount} disabled={!newMountTarget}>
              <Plus class="h-3.5 w-3.5" />
            </Button>
          </div>
        </div>
      {/if}

      <!-- Typed Parameters (with Promote pin toggle when inside a Subgraph!) -->
      {#each meta.fields as field (field.key)}
        {@const params = isSink ? sinkSpec!.params : nodeSpec!.params}
        {@const currentVal = params[field.key]}
        {@const promotedName = findPromotedName(field.key)}
        <div class="space-y-1.5">
          {#if field.type === "boolean"}
            <div class="flex items-center justify-between gap-2 py-0.5">
              <label for={`f-${field.key}`} class="text-xs text-foreground cursor-pointer">
                {field.label}
              </label>
              <div class="flex items-center gap-1.5">
                {#if enclosingSubgraph && !isSink}
                  <button
                    type="button"
                    onclick={() =>
                      togglePromoteField(
                        field.key,
                        typeof currentVal === "boolean" ? currentVal : Boolean(field.defaultValue),
                      )}
                    title={promotedName
                      ? `Promoted as '${promotedName}' (click to unpromote)`
                      : "Promote parameter to outer Subgraph"}
                    class={cn(
                      "rounded p-1 transition-colors cursor-pointer",
                      promotedName
                        ? "bg-violet-500/15 text-violet-600 dark:text-violet-400"
                        : "text-muted-foreground/60 hover:text-foreground",
                    )}
                  >
                    <Pin class="h-3 w-3" />
                  </button>
                {/if}
                <Switch
                  id={`f-${field.key}`}
                  checked={typeof currentVal === "boolean" ? currentVal : Boolean(field.defaultValue)}
                  onCheckedChange={(v) => setParam(field.key, v)}
                />
              </div>
            </div>
          {:else}
            <div class="flex items-center justify-between gap-2">
              <label for={`f-${field.key}`} class="text-[11px] font-medium text-muted-foreground">
                {field.label}
              </label>
              {#if enclosingSubgraph && !isSink}
                <button
                  type="button"
                  onclick={() => togglePromoteField(field.key, currentVal ?? field.defaultValue)}
                  title={promotedName
                    ? `Promoted as '${promotedName}' (click to unpromote)`
                    : "Promote parameter to outer Subgraph"}
                  class={cn(
                    "inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[10px] transition-colors cursor-pointer",
                    promotedName
                      ? "bg-violet-500/15 font-medium text-violet-600 dark:text-violet-400"
                      : "text-muted-foreground/60 hover:bg-accent hover:text-foreground",
                  )}
                >
                  <Pin class="h-2.5 w-2.5" />
                  {promotedName ? promotedName : "Promote"}
                </button>
              {/if}
            </div>

            {#if field.type === "select" && field.options}
              <Select
                value={typeof currentVal === "string" ? currentVal : String(field.defaultValue ?? "")}
                options={field.options}
                onValueChange={(v) => setParam(field.key, v)}
              />
            {:else if field.type === "number"}
              <Input
                id={`f-${field.key}`}
                type="number"
                value={currentVal != null ? String(currentVal) : ""}
                placeholder={field.placeholder}
                oninput={(e) => {
                  const raw = e.currentTarget.value.trim();
                  setParam(field.key, raw === "" ? undefined : Number(raw));
                }}
              />
            {:else if field.type === "string_list"}
              <Input
                id={`f-${field.key}`}
                value={field.key in listDrafts
                  ? listDrafts[field.key]
                  : Array.isArray(currentVal)
                    ? (currentVal as string[]).join(", ")
                    : ""}
                placeholder={field.placeholder}
                class="font-mono"
                oninput={(e) => {
                  const raw = e.currentTarget.value;
                  listDrafts = { ...listDrafts, [field.key]: raw };
                  const items = raw
                    .split(",")
                    .map((s) => s.trim())
                    .filter(Boolean);
                  setParam(field.key, items.length > 0 ? items : undefined);
                }}
                onblur={() => {
                  const next = { ...listDrafts };
                  delete next[field.key];
                  listDrafts = next;
                }}
              />
            {:else if field.type === "code"}
              <textarea
                id={`f-${field.key}`}
                rows={6}
                value={typeof currentVal === "string" ? currentVal : ""}
                placeholder={field.placeholder}
                oninput={(e) => setParam(field.key, e.currentTarget.value)}
                class="w-full rounded-md border border-input bg-background p-2 font-mono text-xs text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              ></textarea>
            {:else}
              <Input
                id={`f-${field.key}`}
                value={typeof currentVal === "string" ? currentVal : ""}
                placeholder={field.placeholder}
                class="font-mono"
                oninput={(e) => setParam(field.key, e.currentTarget.value)}
              />
            {/if}
          {/if}
          {#if field.hint}
            <p class="text-[10px] text-muted-foreground">{field.hint}</p>
          {/if}
        </div>
      {/each}

      {#if !subgraphId && !isSink && exclusiveNodes[itemId]}
        <div class="rounded-md border border-border bg-muted/60 p-2.5 text-[11px] text-muted-foreground">
          Exclusively owned by <span class="font-mono font-medium text-foreground">{exclusiveNodes[itemId]}</span>. Browsing in Commander is read-only to protect overlay consistency.
        </div>
      {/if}
    </div>

    <!-- Footer: Open in Commander ONLY for root-level VFS Nodes (including Subgraph instances!) -->
    {#if !isSink && !subgraphId}
      <div class="border-t border-border p-3">
        <Button
          variant="outline"
          size="sm"
          class="w-full justify-center"
          onclick={() => onOpenInCommander(itemId, primaryUpstream)}
        >
          <FolderSearch class="h-3.5 w-3.5" />
          Open VFS in Commander
        </Button>
      </div>
    {/if}
  </div>
{/if}
