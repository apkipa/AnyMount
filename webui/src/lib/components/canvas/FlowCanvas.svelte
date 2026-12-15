<script lang="ts">
  import { SvelteFlowProvider, type Edge } from "@xyflow/svelte";
  import FlowCanvasInner from "./FlowCanvasInner.svelte";
  import type { GraphDoc, NodePos, SinkRuntime } from "$lib/api";
  import type { PendingLink } from "$lib/schema";

  interface Props {
    active: boolean;
    graphName: string;
    doc: GraphDoc;
    subgraphStack: string[];
    sinksRuntime: SinkRuntime[];
    exclusiveNodes: Record<string, string>;
    nodeWritableMap: Record<string, boolean>;
    highlightedIssueIds: Set<string>;
    selectedId: string | null;
    dark: boolean;
    busy: boolean;
    canUndo: boolean;
    canRedo: boolean;
    platform?: string;
    nodeKinds: string[];
    sinkKinds: string[];
    draggingKind?: string | null;
    onSelect: (flowId: string | null) => void;
    onConnect: (
      source: string,
      sourceHandle: string | null | undefined,
      target: string,
      targetHandle: string | null | undefined,
    ) => void;
    onDeleteItems: (nodeFlowIds: string[], edges: Edge[]) => void;
    onDuplicateItems: (nodeFlowIds: string[]) => void;
    onLayoutChange: (positions: Record<string, NodePos>) => void;
    onAddKind: (
      kind: string,
      position: NodePos,
      subgraphDefId?: string,
      linkFrom?: PendingLink,
    ) => void;
    onStartSink: (sinkId: string) => void;
    onStopSink: (sinkId: string) => void;
    onEnterSubgraph: (subgraphId: string) => void;
    onNavigateBreadcrumb: (depth: number) => void;
    onPackSelected: (selectedNodeIds: string[]) => void;
    onUnpackSubgraph: (instId: string) => void;
    onCreateSubgraph: () => void;
    onSetSubgraphOutput: (nodeId: string) => void;
    onAddSubgraphPort: () => void;
    onRemoveSubgraphPort: (port: string) => void;
    onOpenInCommander: (nodeId: string, upstreamId: string | null) => void;
    onCopyEndpoint: (endpoint: string) => void;
    onUndo: () => void;
    onRedo: () => void;
  }

  let props: Props = $props();
  let innerRef = $state<{
    dropPointToFlow: (x: number, y: number) => NodePos | null;
    viewportCenterFlow: (offsetIndex?: number) => NodePos;
    focusNode: (flowId: string) => void;
  } | null>(null);

  export function dropPointToFlow(x: number, y: number): NodePos | null {
    return innerRef?.dropPointToFlow(x, y) ?? null;
  }

  export function viewportCenterFlow(offsetIndex = 0): NodePos {
    return innerRef?.viewportCenterFlow(offsetIndex) ?? { x: 180, y: 140 };
  }

  export function focusNode(flowId: string) {
    innerRef?.focusNode(flowId);
  }
</script>

<SvelteFlowProvider>
  <FlowCanvasInner bind:this={innerRef} {...props} />
</SvelteFlowProvider>
