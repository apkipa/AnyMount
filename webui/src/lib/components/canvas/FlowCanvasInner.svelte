<script lang="ts">
  import { untrack } from "svelte";
  import {
    SvelteFlow,
    Background,
    Controls,
    MiniMap,
    Panel,
    MarkerType,
    useSvelteFlow,
    type Node,
    type Edge,
    type Connection,
    type NodeTypes,
    type Viewport,
    type OnConnectStart,
    type OnConnectEnd,
  } from "@xyflow/svelte";
  import {
    ArrowLeft,
    ArrowUpRight,
    Box,
    ChevronRight,
    Copy,
    FolderSearch,
    LayoutGrid,
    LogOut,
    Maximize2,
    PackageOpen,
    PackagePlus,
    Play,
    Plus,
    Redo2,
    Search,
    Square,
    Trash2,
    Undo2,
    Unlink,
  } from "@lucide/svelte";
  import VfsFlowNode, { type VfsNodeData } from "./VfsFlowNode.svelte";
  import SinkFlowNode, { type SinkNodeData } from "./SinkFlowNode.svelte";
  import SubgraphFlowNode, { type SubgraphNodeData } from "./SubgraphFlowNode.svelte";
  import SubgraphBoundaryNode, { type BoundaryNodeData } from "./SubgraphBoundaryNode.svelte";
  import NodeKindIcon from "$lib/components/NodeKindIcon.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import ContextMenu, { type ContextMenuItem } from "$lib/components/ui/ContextMenu.svelte";
  import type { GraphDoc, NodePos, SinkRuntime } from "$lib/api";
  import {
    autoLayoutDoc,
    autoLayoutSubgraph,
    getNodeCatalog,
    getNodeInputs,
    getNodeMeta,
    isKindAvailable,
    summarizeNodeParams,
    summarizeSinkParams,
    wouldCreateCycleInNodes,
    type PendingLink,
  } from "$lib/schema";
  import { cn } from "$lib/utils";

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

  let {
    active,
    graphName,
    doc,
    subgraphStack,
    sinksRuntime,
    exclusiveNodes,
    nodeWritableMap,
    highlightedIssueIds,
    selectedId,
    dark,
    busy,
    canUndo,
    canRedo,
    platform,
    nodeKinds,
    sinkKinds,
    draggingKind = null,
    onSelect,
    onConnect,
    onDeleteItems,
    onDuplicateItems,
    onLayoutChange,
    onAddKind,
    onStartSink,
    onStopSink,
    onEnterSubgraph,
    onNavigateBreadcrumb,
    onPackSelected,
    onUnpackSubgraph,
    onCreateSubgraph,
    onSetSubgraphOutput,
    onAddSubgraphPort,
    onRemoveSubgraphPort,
    onOpenInCommander,
    onCopyEndpoint,
    onUndo,
    onRedo,
  }: Props = $props();

  const { fitView, screenToFlowPosition, getViewport, setViewport } = useSvelteFlow();
  const FIT_OPTS = { padding: 0.24, maxZoom: 1.02 } as const;
  const fitCanvas = (duration = 200) => fitView({ ...FIT_OPTS, duration });
  const nodeTypes: NodeTypes = {
    vfs: VfsFlowNode as unknown as NodeTypes[string],
    sink: SinkFlowNode as unknown as NodeTypes[string],
    subgraph: SubgraphFlowNode as unknown as NodeTypes[string],
    boundary: SubgraphBoundaryNode as unknown as NodeTypes[string],
  };

  let containerEl: HTMLDivElement | null = $state(null);
  let nodes = $state.raw<Node[]>([]);
  let edges = $state.raw<Edge[]>([]);
  let isDragging = false;
  let dragStartPos = new Map<string, NodePos>();
  let quickAddOpen = $state(false);
  let quickAddScreen = $state({ x: 240, y: 180 });
  let quickAddFlow = $state<NodePos>({ x: 180, y: 120 });
  let quickAddLink = $state<PendingLink | null>(null);
  let quickAddOpenedAt = 0;
  let quickAddEl: HTMLDivElement | null = $state(null);
  let quickSearch = $state("");
  let quickHighlightIdx = $state(0);
  let quickInputEl: HTMLInputElement | null = $state(null);
  let connectStartPt: { x: number; y: number } | null = null;
  let lastScopeKey = "";
  const savedViewports = new Map<string, Viewport>();
  let lastAppliedSelectedId: string | null | undefined = undefined;
  let ctxMenu = $state<{ open: boolean; x: number; y: number; items: ContextMenuItem[] }>({
    open: false,
    x: 0,
    y: 0,
    items: [],
  });

  const activeSubgraphId = $derived(
    subgraphStack.length > 0 ? subgraphStack[subgraphStack.length - 1] : null,
  );
  const activeSubgraphDef = $derived(
    activeSubgraphId ? doc.subgraphs?.[activeSubgraphId] ?? null : null,
  );

  // Track multi-selected concrete nodes (VFS + Sinks) & VFS-only nodes
  const selectedFlowIds = $derived(
    nodes
      .filter((n) => n.selected && !n.id.startsWith("sg:"))
      .map((n) => n.id),
  );
  const selectedVfsIds = $derived(
    selectedFlowIds.filter((id) => !id.startsWith("sink:")),
  );
  const selectedEdges = $derived(edges.filter((e) => e.selected));

  export function dropPointToFlow(clientX: number, clientY: number): NodePos | null {
    if (!containerEl) return null;
    const rect = containerEl.getBoundingClientRect();
    if (
      clientX < rect.left ||
      clientX > rect.right ||
      clientY < rect.top ||
      clientY > rect.bottom
    ) {
      return null;
    }
    const pos = screenToFlowPosition({ x: clientX, y: clientY });
    return { x: Math.round(pos.x - 105), y: Math.round(pos.y - 34) };
  }

  export function viewportCenterFlow(offsetIndex = 0): NodePos {
    if (!containerEl) return { x: 180 + offsetIndex * 32, y: 140 + offsetIndex * 24 };
    const rect = containerEl.getBoundingClientRect();
    const pos = screenToFlowPosition({
      x: rect.left + rect.width * 0.5 + (offsetIndex % 4) * 28,
      y: rect.top + rect.height * 0.48 + (offsetIndex % 4) * 22,
    });
    return { x: Math.round(pos.x - 105), y: Math.round(pos.y - 34) };
  }

  export function focusNode(flowId: string) {
    setTimeout(() => {
      fitView({ nodes: [{ id: flowId }], duration: 240, padding: 0.65, maxZoom: 1.15 });
    }, 30);
  }

  function initialViewportForNodes(nodeList: Node[]): Viewport {
    if (nodeList.length === 0 || !containerEl) {
      return { x: 0, y: 0, zoom: 1 };
    }
    const rect = containerEl.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) {
      return { x: 0, y: 0, zoom: 1 };
    }
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (const n of nodeList) {
      const w = n.measured?.width ?? (n.type === "sink" ? 270 : 220);
      const h = n.measured?.height ?? 86;
      if (n.position.x < minX) minX = n.position.x;
      if (n.position.y < minY) minY = n.position.y;
      if (n.position.x + w > maxX) maxX = n.position.x + w;
      if (n.position.y + h > maxY) maxY = n.position.y + h;
    }
    const graphW = maxX - minX;
    const graphH = maxY - minY;
    const x =
      graphW > rect.width - 120
        ? Math.round(60 - minX)
        : Math.round(rect.width / 2 - (minX + maxX) / 2);
    const y =
      graphH > rect.height - 120
        ? Math.round(60 - minY)
        : Math.round(rect.height / 2 - (minY + maxY) / 2);
    return { x, y, zoom: 1 };
  }

  // Reconcile SvelteFlow nodes & edges cleanly without nuking live positions/measured dimensions.
  $effect(() => {
    const currentGraphName = graphName;
    const currentDoc = doc;
    const currentSgId = activeSubgraphId;
    const currentSgDef = activeSubgraphDef;
    const currentSinks = sinksRuntime;
    const currentExcl = exclusiveNodes;
    const currentWritable = nodeWritableMap;
    const currentHighlighted = highlightedIssueIds;
    const currentSelected = selectedId;
    const currentBusy = busy;

    if (isDragging) return;

    const scopeKey = `${currentGraphName}::${currentSgId ?? ""}`;
    const switchedScope = scopeKey !== lastScopeKey;
    const existingById = new Map<string, Node>(
      untrack(() => nodes).map((n) => [n.id, n]),
    );
    const selectedChanged = currentSelected !== lastAppliedSelectedId;
    // Preserve SvelteFlow's live multi-selection whenever the user selected via canvas click/Shift+click/marquee.
    const preserveLiveSelection =
      !switchedScope &&
      (!selectedChanged ||
        (currentSelected !== null && Boolean(existingById.get(currentSelected)?.selected)));
    lastAppliedSelectedId = currentSelected;

    const scopeNodes = currentSgDef ? currentSgDef.nodes : currentDoc.nodes;
    const scopeUi = currentSgDef ? currentSgDef.ui : currentDoc.ui;
    const computedFallback = currentSgDef
      ? autoLayoutSubgraph(currentSgDef)
      : autoLayoutDoc(currentDoc);
    const runtimeById = new Map(currentSinks.map((s) => [s.id, s]));

    const nextNodes: Node[] = [];
    const resolvePos = (id: string, prev: Node | undefined, fallback: NodePos): NodePos => {
      const saved = scopeUi[id];
      if (saved) return { x: saved.x, y: saved.y };
      if (prev) return prev.position;
      const auto = computedFallback[id] ?? fallback;
      return { x: auto.x, y: auto.y };
    };

    // Virtual Inputs boundary node inside a Subgraph
    if (currentSgDef) {
      const prevIn = switchedScope ? undefined : existingById.get("sg:inputs");
      const inData: BoundaryNodeData = {
        role: "inputs",
        ports: currentSgDef.inputs,
        onAddPort: onAddSubgraphPort,
        onRemovePort: onRemoveSubgraphPort,
      };
      nextNodes.push({
        ...(prevIn ?? {}),
        id: "sg:inputs",
        type: "boundary",
        position: resolvePos("sg:inputs", prevIn, { x: 40, y: 180 }),
        deletable: false,
        selected: false,
        data: inData,
      });
    }

    // Concrete VFS nodes + Subgraph instance nodes in this scope
    for (const [id, spec] of Object.entries(scopeNodes)) {
      const prev = switchedScope ? undefined : existingById.get(id);
      const pos = resolvePos(id, prev, { x: 240, y: 120 });
      const isHighlighted = currentHighlighted.has(id);

      if (spec.kind === "subgraph") {
        const sgRef = String(spec.params.subgraph ?? "");
        const refDef = currentDoc.subgraphs?.[sgRef];
        const data: SubgraphNodeData = {
          nodeId: id,
          subgraphId: sgRef,
          inputs: refDef?.inputs ?? [],
          innerNodeCount: refDef ? Object.keys(refDef.nodes).length : 0,
          promotedCount: refDef ? Object.keys(refDef.params).length : 0,
          issueHighlighted: isHighlighted,
          onEnterSubgraph,
        };
        nextNodes.push({
          ...(prev ?? {}),
          id,
          type: "subgraph",
          position: pos,
          selected: preserveLiveSelection ? Boolean(prev?.selected) : currentSelected === id,
          data,
        });
      } else {
        const meta = getNodeMeta(spec.kind);
        const data: VfsNodeData = {
          nodeId: id,
          kind: spec.kind,
          label: meta.label,
          category: meta.category === "source" ? "source" : "operator",
          portModel: meta.portModel,
          summary: summarizeNodeParams(spec),
          writable: spec.kind === "local" ? Boolean(spec.params.writable) : Boolean(currentWritable[id]),
          exclusiveOwner: !currentSgDef ? (currentExcl[id] ?? null) : null,
          issueHighlighted: isHighlighted,
        };
        nextNodes.push({
          ...(prev ?? {}),
          id,
          type: "vfs",
          position: pos,
          selected: preserveLiveSelection ? Boolean(prev?.selected) : currentSelected === id,
          data,
        });
      }
    }

    // Virtual Output boundary node inside a Subgraph OR real Mount Sinks at root level
    if (currentSgDef) {
      const prevOut = switchedScope ? undefined : existingById.get("sg:output");
      const outData: BoundaryNodeData = {
        role: "output",
        ports: [],
        outputTarget: currentSgDef.output,
      };
      nextNodes.push({
        ...(prevOut ?? {}),
        id: "sg:output",
        type: "boundary",
        position: resolvePos("sg:output", prevOut, { x: 640, y: 180 }),
        deletable: false,
        selected: false,
        data: outData,
      });
    } else {
      for (const [id, spec] of Object.entries(currentDoc.sinks)) {
        const flowId = `sink:${id}`;
        const meta = getNodeMeta(spec.kind);
        const prev = switchedScope ? undefined : existingById.get(flowId);
        const pos = resolvePos(flowId, prev, { x: 480, y: 120 });
        const data: SinkNodeData = {
          sinkId: id,
          kind: spec.kind,
          label: meta.label,
          configSummary: summarizeSinkParams(spec),
          connected: Boolean(spec.root && scopeNodes[spec.root]),
          runtime: runtimeById.get(id) ?? null,
          issueHighlighted: currentHighlighted.has(flowId),
          busy: currentBusy,
          onStartSink,
          onStopSink,
        };
        nextNodes.push({
          ...(prev ?? {}),
          id: flowId,
          type: "sink",
          position: pos,
          selected: preserveLiveSelection ? Boolean(prev?.selected) : currentSelected === flowId,
          data,
        });
      }
    }

    // Build edges for this scope
    const nextEdges: Edge[] = [];
    for (const [id, spec] of Object.entries(scopeNodes)) {
      const inputs = getNodeInputs(spec);
      inputs.forEach((inp, idx) => {
        if (currentSgDef && inp.target.startsWith("$")) {
          const portName = inp.target.slice(1);
          if (!currentSgDef.inputs.includes(portName)) return;
          nextEdges.push({
            id: `e:sg_in:${portName}->${id}:${inp.handle}:${idx}`,
            source: "sg:inputs",
            sourceHandle: `in:${portName}`,
            target: id,
            targetHandle: inp.handle,
            type: "smoothstep",
            label: inp.label,
            markerEnd: { type: MarkerType.ArrowClosed, width: 16, height: 16 },
            style: "stroke: oklch(0.62 0.2 290);",
          });
          return;
        }
        if (!scopeNodes[inp.target]) return;
        const isUpper = inp.handle === "upper";
        nextEdges.push({
          id: `e:${inp.target}->${id}:${inp.handle}:${inp.label ?? idx}`,
          source: inp.target,
          sourceHandle: "vfs",
          target: id,
          targetHandle: inp.handle,
          type: "smoothstep",
          label: inp.label,
          animated: false,
          markerEnd: { type: MarkerType.ArrowClosed, width: 16, height: 16 },
          style: isUpper ? "stroke: oklch(0.72 0.17 70); stroke-dasharray: 5 3;" : undefined,
        });
      });
    }

    if (currentSgDef) {
      if (currentSgDef.output && scopeNodes[currentSgDef.output]) {
        nextEdges.push({
          id: `e:${currentSgDef.output}->sg:output`,
          source: currentSgDef.output,
          sourceHandle: "vfs",
          target: "sg:output",
          targetHandle: "out",
          type: "smoothstep",
          markerEnd: { type: MarkerType.ArrowClosed, width: 16, height: 16 },
          style: "stroke: oklch(0.62 0.2 290);",
        });
      }
    } else {
      for (const [id, spec] of Object.entries(currentDoc.sinks)) {
        if (!spec.root || !scopeNodes[spec.root]) continue;
        const running = runtimeById.get(id)?.status === "running";
        nextEdges.push({
          id: `e:${spec.root}->sink:${id}`,
          source: spec.root,
          sourceHandle: "vfs",
          target: `sink:${id}`,
          targetHandle: "root",
          type: "smoothstep",
          animated: active && running,
          markerEnd: { type: MarkerType.ArrowClosed, width: 16, height: 16 },
          style: running ? "stroke: oklch(0.65 0.17 155);" : undefined,
        });
      }
    }

    nodes = nextNodes;
    edges = nextEdges;

    if (switchedScope) {
      if (lastScopeKey) {
        savedViewports.set(lastScopeKey, getViewport());
      }
      lastScopeKey = scopeKey;
      const targetVp = savedViewports.get(scopeKey) ?? initialViewportForNodes(nextNodes);
      savedViewports.set(scopeKey, targetVp);
      queueMicrotask(() => {
        setViewport(targetVp, { duration: 0 });
      });
    }
  });

  function isValidConnection(conn: Connection | Edge): boolean {
    const src = conn.source;
    const dst = conn.target;
    if (!src || !dst || src === dst) return false;
    if (src.startsWith("sink:") || src === "sg:output") return false;
    if (dst === "sg:inputs") return false;
    if (dst === "sg:output") return src !== "sg:inputs";
    if (dst.startsWith("sink:")) return !activeSubgraphDef;
    const scopeNodes = activeSubgraphDef ? activeSubgraphDef.nodes : doc.nodes;
    const targetSpec = scopeNodes[dst];
    if (!targetSpec) return false;
    if (getNodeMeta(targetSpec.kind).portModel === "none") return false;
    return !wouldCreateCycleInNodes(scopeNodes, src, dst);
  }

  function handleConnect(conn: Connection) {
    if (!isValidConnection(conn)) return;
    onConnect(conn.source, conn.sourceHandle, conn.target, conn.targetHandle);
  }

  function pointerClientXY(event: MouseEvent | TouchEvent): { x: number; y: number } | null {
    if ("changedTouches" in event && event.changedTouches.length > 0) {
      const t = event.changedTouches[0];
      return { x: t.clientX, y: t.clientY };
    }
    if ("clientX" in event) {
      return { x: event.clientX, y: event.clientY };
    }
    return null;
  }

  const handleConnectStart: OnConnectStart = (event) => {
    connectStartPt = pointerClientXY(event);
  };

  const handleConnectEnd: OnConnectEnd = (event, connectionState) => {
    const startPt = connectStartPt;
    connectStartPt = null;
    if (connectionState.isValid || connectionState.toNode) return;
    if (!connectionState.fromNode || !connectionState.fromHandle) return;
    const endPt = pointerClientXY(event);
    if (!endPt) return;
    // Ignore accidental short clicks on a handle
    if (startPt && Math.hypot(endPt.x - startPt.x, endPt.y - startPt.y) < 12) return;
    if (containerEl) {
      const rect = containerEl.getBoundingClientRect();
      if (
        endPt.x < rect.left ||
        endPt.x > rect.right ||
        endPt.y < rect.top ||
        endPt.y > rect.bottom
      ) {
        return;
      }
    }
    openQuickAdd(endPt.x, endPt.y, {
      nodeId: connectionState.fromNode.id,
      handleId: connectionState.fromHandle.id ?? null,
      handleType: connectionState.fromHandle.type,
    });
  };

  function handleNodeDragStart() {
    isDragging = true;
    dragStartPos = new Map(
      nodes.map((n) => [n.id, { x: Math.round(n.position.x), y: Math.round(n.position.y) }]),
    );
  }

  function handleNodeDragStop() {
    isDragging = false;
    let moved = false;
    const nextPos: Record<string, NodePos> = {};
    for (const n of nodes) {
      const x = Math.round(n.position.x);
      const y = Math.round(n.position.y);
      nextPos[n.id] = { x, y };
      const start = dragStartPos.get(n.id);
      if (!start || start.x !== x || start.y !== y) {
        moved = true;
      }
    }
    dragStartPos = new Map();
    if (moved) {
      onLayoutChange(nextPos);
    }
  }

  function handleAutoLayout() {
    const pos = activeSubgraphDef
      ? autoLayoutSubgraph(activeSubgraphDef)
      : autoLayoutDoc(doc);
    nodes = nodes.map((n) => (pos[n.id] ? { ...n, position: { ...pos[n.id] } } : n));
    onLayoutChange(pos);
    setTimeout(() => fitCanvas(220), 50);
  }

  function closeQuickAdd() {
    quickAddOpen = false;
    quickAddLink = null;
  }

  function openQuickAdd(clientX: number, clientY: number, link: PendingLink | null = null) {
    closeContextMenu();
    const pad = 8;
    quickAddScreen = {
      x: Math.max(pad, Math.min(clientX, window.innerWidth - 268 - pad)),
      y: Math.max(pad, Math.min(clientY, window.innerHeight - 360 - pad)),
    };
    quickAddFlow = screenToFlowPosition({ x: clientX, y: clientY });
    quickAddLink = link;
    quickAddOpenedAt = performance.now();
    quickSearch = "";
    quickHighlightIdx = 0;
    quickAddOpen = true;
    queueMicrotask(() => {
      if (quickAddEl) {
        const rect = quickAddEl.getBoundingClientRect();
        quickAddScreen = {
          x: Math.max(pad, Math.min(clientX, window.innerWidth - rect.width - pad)),
          y: Math.max(pad, Math.min(clientY, window.innerHeight - rect.height - pad)),
        };
      }
      quickInputEl?.focus();
    });
  }

  $effect(() => {
    if (!quickAddOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      if (quickAddEl && e.target instanceof globalThis.Node && quickAddEl.contains(e.target)) {
        return;
      }
      closeQuickAdd();
    };
    const onResize = () => closeQuickAdd();
    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("resize", onResize);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("resize", onResize);
    };
  });

  function describePendingLink(link: PendingLink): string {
    if (link.nodeId === "sg:inputs") {
      return `From $${link.handleId?.slice(3) ?? "in"} →`;
    }
    if (link.nodeId === "sg:output") {
      return "← Connect to Subgraph Output";
    }
    if (link.nodeId.startsWith("sink:")) {
      return `← Mount into ${link.nodeId.slice(5)}`;
    }
    if (link.handleType === "source") {
      return `From ${link.nodeId} →`;
    }
    const suffix =
      link.handleId && link.handleId !== "input"
        ? ` (${link.handleId.replace(/^port:/, "")})`
        : "";
    return `← Into ${link.nodeId}${suffix}`;
  }

  function handlePaneDoubleClick(e: MouseEvent) {
    const target = e.target as HTMLElement | null;
    if (target?.closest(".svelte-flow__node") || target?.closest(".svelte-flow__controls")) {
      return;
    }
    openQuickAdd(e.clientX, e.clientY);
  }

  const filteredCatalog = $derived.by(() => {
    const q = quickSearch.trim().toLowerCase();
    const link = quickAddLink;
    return getNodeCatalog().filter((m) => {
      // Sinks (OS mounts) only live at root graph level, not inside macro subgraphs.
      if (activeSubgraphDef && m.category === "sink") return false;
      // When released from a handle, show only direction-compatible targets.
      if (link?.handleType === "source" && m.category === "source") return false;
      if (link?.handleType === "target" && m.category === "sink") return false;
      if (!q) return true;
      return (
        m.kind.toLowerCase().includes(q) ||
        m.label.toLowerCase().includes(q) ||
        m.description.toLowerCase().includes(q)
      );
    });
  });

  const filteredSubgraphDefs = $derived.by(() => {
    const q = quickSearch.trim().toLowerCase();
    const link = quickAddLink;
    return Object.keys(doc.subgraphs ?? {}).filter((id) => {
      if (id === activeSubgraphId) return false;
      if (link?.handleType === "source" && (doc.subgraphs?.[id]?.inputs.length ?? 0) === 0) {
        return false;
      }
      return !q || id.toLowerCase().includes(q);
    });
  });

  interface QuickFlatItem {
    key: string;
    kind: string;
    subgraphDefId?: string;
    available: boolean;
  }

  const quickFlatItems = $derived.by(() => {
    const out: QuickFlatItem[] = [];
    for (const sgId of filteredSubgraphDefs) {
      out.push({ key: `sg:${sgId}`, kind: "subgraph", subgraphDefId: sgId, available: true });
    }
    for (const cat of ["source", "operator", "sink"] as const) {
      for (const item of filteredCatalog) {
        if (item.category !== cat) continue;
        const avail = isKindAvailable(item, platform, nodeKinds, sinkKinds);
        out.push({ key: item.kind, kind: item.kind, available: avail.available });
      }
    }
    return out;
  });

  const quickIndexByKey = $derived(
    new Map(quickFlatItems.map((it, idx) => [it.key, idx])),
  );

  const quickAvailableIndices = $derived(
    quickFlatItems
      .map((it, idx) => ({ it, idx }))
      .filter(({ it }) => it.available)
      .map(({ idx }) => idx),
  );

  $effect(() => {
    const avail = quickAvailableIndices;
    if (avail.length === 0) {
      quickHighlightIdx = -1;
    } else if (!avail.includes(quickHighlightIdx)) {
      quickHighlightIdx = avail[0];
    }
  });

  function pickQuickKind(kind: string, subgraphDefId?: string) {
    const link = quickAddLink;
    closeQuickAdd();
    const dropPos: NodePos =
      link?.handleType === "source"
        ? { x: Math.round(quickAddFlow.x), y: Math.round(quickAddFlow.y - 34) }
        : link?.handleType === "target"
          ? { x: Math.round(quickAddFlow.x - 216), y: Math.round(quickAddFlow.y - 34) }
          : { x: Math.round(quickAddFlow.x - 105), y: Math.round(quickAddFlow.y - 34) };
    onAddKind(kind, dropPos, subgraphDefId, link ?? undefined);
  }

  function closeContextMenu() {
    ctxMenu = { ...ctxMenu, open: false };
  }

  function openContextMenu(x: number, y: number, items: ContextMenuItem[]) {
    closeQuickAdd();
    ctxMenu = { open: true, x, y, items };
  }

  function selectAllConcreteNodes() {
    const concrete = nodes.filter((n) => !n.id.startsWith("sg:"));
    if (concrete.length === 0) return;
    nodes = nodes.map((n) => ({ ...n, selected: !n.id.startsWith("sg:") }));
    onSelect(concrete[concrete.length - 1].id);
  }

  function clearCanvasSelection() {
    nodes = nodes.map((n) => (n.selected ? { ...n, selected: false } : n));
    edges = edges.map((e) => (e.selected ? { ...e, selected: false } : e));
    onSelect(null);
  }

  function firstUpstreamOf(nodeId: string): string | null {
    const scopeNodes = activeSubgraphDef ? activeSubgraphDef.nodes : doc.nodes;
    const spec = scopeNodes[nodeId];
    if (!spec) return null;
    const inputs = getNodeInputs(spec);
    const first = inputs.find((i) => !i.target.startsWith("$") && Boolean(scopeNodes[i.target]));
    return first?.target ?? null;
  }

  function buildMultiSelectionMenu(ids: string[]): ContextMenuItem[] {
    const vfsOnly = ids.filter((id) => !id.startsWith("sink:"));
    const items: ContextMenuItem[] = [
      { type: "label", label: `${ids.length} selected` },
    ];
    if (vfsOnly.length >= 1) {
      items.push({
        id: "pack-multi",
        label: `Pack ${vfsOnly.length} node${vfsOnly.length === 1 ? "" : "s"} into Subgraph`,
        shortcut: "Ctrl+G",
        icon: PackagePlus,
        onSelect: () => onPackSelected(vfsOnly),
      });
    }
    items.push(
      {
        id: "dup-multi",
        label: `Duplicate (${ids.length})`,
        shortcut: "Ctrl+D",
        icon: Copy,
        onSelect: () => onDuplicateItems(ids),
      },
      { type: "separator" },
      {
        id: "del-multi",
        label: `Delete (${ids.length})`,
        shortcut: "Del",
        icon: Trash2,
        destructive: true,
        onSelect: () => onDeleteItems(ids, []),
      },
    );
    return items;
  }

  function handleNodeContextMenu(node: Node, event: MouseEvent) {
    event.preventDefault();
    if (node.id === "sg:inputs") {
      openContextMenu(event.clientX, event.clientY, [
        { type: "label", label: "Subgraph Inputs" },
        {
          id: "sg-add-port",
          label: "Add Input Port",
          icon: Plus,
          onSelect: onAddSubgraphPort,
        },
        ...(subgraphStack.length > 0
          ? [
              { type: "separator" } as ContextMenuItem,
              {
                id: "sg-back",
                label: "Back to Parent",
                shortcut: "Esc",
                icon: ArrowLeft,
                onSelect: () => onNavigateBreadcrumb(subgraphStack.length - 1),
              } as ContextMenuItem,
            ]
          : []),
      ]);
      return;
    }
    if (node.id === "sg:output") {
      openContextMenu(event.clientX, event.clientY, [
        { type: "label", label: "Subgraph Output" },
        {
          id: "sg-back-out",
          label: "Back to Parent",
          shortcut: "Esc",
          icon: ArrowLeft,
          onSelect: () => onNavigateBreadcrumb(Math.max(0, subgraphStack.length - 1)),
        },
      ]);
      return;
    }

    // If right-clicked node is part of a multi-selection, show batch actions!
    if (selectedFlowIds.length > 1 && selectedFlowIds.includes(node.id)) {
      openContextMenu(event.clientX, event.clientY, buildMultiSelectionMenu(selectedFlowIds));
      return;
    }

    onSelect(node.id);

    if (!activeSubgraphDef && node.id.startsWith("sink:")) {
      const sinkId = node.id.slice(5);
      const spec = doc.sinks[sinkId];
      const rt = sinksRuntime.find((s) => s.id === sinkId);
      const running = rt?.status === "running";
      const items: ContextMenuItem[] = [
        { type: "label", label: `${sinkId} · ${spec ? getNodeMeta(spec.kind).label : "Mount"}` },
        running
          ? {
              id: "sink-stop",
              label: "Unmount",
              icon: Square,
              disabled: busy,
              onSelect: () => onStopSink(sinkId),
            }
          : {
              id: "sink-start",
              label: "Mount",
              icon: Play,
              disabled: busy,
              onSelect: () => onStartSink(sinkId),
            },
      ];
      if (rt?.endpoint) {
        items.push({
          id: "sink-copy-ep",
          label: "Copy mount address",
          icon: Copy,
          onSelect: () => onCopyEndpoint(rt.endpoint!),
        });
      }
      items.push(
        { type: "separator" },
        {
          id: "sink-dup",
          label: "Duplicate",
          shortcut: "Ctrl+D",
          icon: Copy,
          onSelect: () => onDuplicateItems([node.id]),
        },
        { type: "separator" },
        {
          id: "sink-del",
          label: "Delete",
          shortcut: "Del",
          icon: Trash2,
          destructive: true,
          onSelect: () => onDeleteItems([node.id], []),
        },
      );
      openContextMenu(event.clientX, event.clientY, items);
      return;
    }

    const scopeNodes = activeSubgraphDef ? activeSubgraphDef.nodes : doc.nodes;
    const spec = scopeNodes[node.id];
    if (!spec) return;

    const items: ContextMenuItem[] = [];
    if (spec.kind === "subgraph") {
      const sgRef = String(spec.params.subgraph ?? "");
      items.push(
        { type: "label", label: `${node.id} · ${sgRef || "subgraph"}` },
        {
          id: "sg-enter",
          label: "Edit inside",
          shortcut: "Enter",
          icon: ArrowUpRight,
          disabled: !sgRef || !doc.subgraphs?.[sgRef],
          onSelect: () => sgRef && onEnterSubgraph(sgRef),
        },
        {
          id: "sg-unpack",
          label: "Unpack in place",
          icon: PackageOpen,
          onSelect: () => onUnpackSubgraph(node.id),
        },
      );
      if (!activeSubgraphDef) {
        items.push({
          id: "sg-commander",
          label: "Open VFS in Commander",
          icon: FolderSearch,
          onSelect: () => onOpenInCommander(node.id, firstUpstreamOf(node.id)),
        });
      }
    } else {
      const meta = getNodeMeta(spec.kind);
      items.push({ type: "label", label: `${node.id} · ${meta.label}` });
      if (!activeSubgraphDef) {
        items.push({
          id: "node-commander",
          label: "Open VFS in Commander",
          icon: FolderSearch,
          onSelect: () => onOpenInCommander(node.id, firstUpstreamOf(node.id)),
        });
      }
      items.push({
        id: "node-pack",
        label: "Pack into Subgraph",
        shortcut: "Ctrl+G",
        icon: PackagePlus,
        onSelect: () => onPackSelected([node.id]),
      });
    }

    if (activeSubgraphDef && activeSubgraphDef.output !== node.id) {
      items.push({
        id: "node-set-out",
        label: "Set as Subgraph Output",
        icon: LogOut,
        onSelect: () => onSetSubgraphOutput(node.id),
      });
    }

    items.push(
      { type: "separator" },
      {
        id: "node-dup",
        label: "Duplicate",
        shortcut: "Ctrl+D",
        icon: Copy,
        onSelect: () => onDuplicateItems([node.id]),
      },
      { type: "separator" },
      {
        id: "node-del",
        label: "Delete",
        shortcut: "Del",
        icon: Trash2,
        destructive: true,
        onSelect: () => onDeleteItems([node.id], []),
      },
    );

    openContextMenu(event.clientX, event.clientY, items);
  }

  function handleEdgeContextMenu(edge: Edge, event: MouseEvent) {
    event.preventDefault();
    const srcLabel = edge.source === "sg:inputs" ? `$${edge.sourceHandle?.slice(3) ?? "in"}` : edge.source;
    const dstLabel = edge.target === "sg:output" ? "Output" : edge.target.replace(/^sink:/, "");
    openContextMenu(event.clientX, event.clientY, [
      { type: "label", label: `${srcLabel} → ${dstLabel}` },
      {
        id: "edge-disconnect",
        label: "Disconnect",
        shortcut: "Del",
        icon: Unlink,
        destructive: true,
        onSelect: () => onDeleteItems([], [edge]),
      },
    ]);
  }

  function handlePaneContextMenu(event: MouseEvent) {
    event.preventDefault();
    const clickX = event.clientX;
    const clickY = event.clientY;
    const items: ContextMenuItem[] = [
      {
        id: "pane-add",
        label: "Add Node...",
        shortcut: "Shift+A",
        icon: Plus,
        onSelect: () => openQuickAdd(clickX, clickY),
      },
      {
        id: "pane-new-sg",
        label: "New Subgraph",
        icon: Box,
        onSelect: onCreateSubgraph,
      },
    ];
    if (subgraphStack.length > 0) {
      items.push({
        id: "pane-back",
        label: "Back to Parent",
        shortcut: "Esc",
        icon: ArrowLeft,
        onSelect: () => onNavigateBreadcrumb(subgraphStack.length - 1),
      });
    }
    items.push(
      { type: "separator" },
      {
        id: "pane-layout",
        label: "Auto Layout",
        shortcut: "L",
        icon: LayoutGrid,
        onSelect: handleAutoLayout,
      },
      {
        id: "pane-fit",
        label: "Fit View",
        shortcut: "F",
        icon: Maximize2,
        onSelect: () => fitCanvas(200),
      },
      {
        id: "pane-select-all",
        label: "Select All",
        shortcut: "Ctrl+A",
        onSelect: selectAllConcreteNodes,
      },
    );
    if (canUndo || canRedo) {
      items.push(
        { type: "separator" },
        {
          id: "pane-undo",
          label: "Undo",
          shortcut: "Ctrl+Z",
          icon: Undo2,
          disabled: !canUndo,
          onSelect: onUndo,
        },
        {
          id: "pane-redo",
          label: "Redo",
          shortcut: "Ctrl+Y",
          icon: Redo2,
          disabled: !canRedo,
          onSelect: onRedo,
        },
      );
    }
    openContextMenu(clickX, clickY, items);
  }

  function isEditableTarget(target: EventTarget | null): boolean {
    const el = target as HTMLElement | null;
    if (!el) return false;
    const tag = el.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
    if (el.isContentEditable) return true;
    return Boolean(el.closest(".cm-editor"));
  }

  function handleCanvasKeyDown(e: KeyboardEvent) {
    if (!active || ctxMenu.open) return;
    if (document.querySelector('[role="dialog"], [role="alertdialog"]')) return;
    if (isEditableTarget(e.target)) return;

    const mod = e.ctrlKey || e.metaKey;
    const key = e.key.toLowerCase();

    if (e.key === "Escape") {
      if (quickAddOpen) {
        e.preventDefault();
        closeQuickAdd();
      } else if (selectedFlowIds.length > 0 || selectedEdges.length > 0 || selectedId) {
        e.preventDefault();
        clearCanvasSelection();
      } else if (subgraphStack.length > 0) {
        e.preventDefault();
        onNavigateBreadcrumb(subgraphStack.length - 1);
      }
      return;
    }

    if (quickAddOpen) return;

    // Undo / Redo
    if (mod && key === "z" && !e.shiftKey) {
      if (canUndo) {
        e.preventDefault();
        onUndo();
      }
      return;
    }
    if ((mod && key === "z" && e.shiftKey) || (mod && key === "y")) {
      if (canRedo) {
        e.preventDefault();
        onRedo();
      }
      return;
    }

    // Select All
    if (mod && key === "a") {
      e.preventDefault();
      selectAllConcreteNodes();
      return;
    }

    // Duplicate selection
    if (mod && key === "d") {
      const targets =
        selectedFlowIds.length > 0
          ? selectedFlowIds
          : selectedId && !selectedId.startsWith("sg:")
            ? [selectedId]
            : [];
      if (targets.length > 0) {
        e.preventDefault();
        onDuplicateItems(targets);
      }
      return;
    }

    // Pack selected VFS nodes into Subgraph
    if (mod && key === "g") {
      const targets =
        selectedVfsIds.length > 0
          ? selectedVfsIds
          : selectedId && !selectedId.startsWith("sink:") && !selectedId.startsWith("sg:")
            ? [selectedId]
            : [];
      if (targets.length > 0) {
        e.preventDefault();
        onPackSelected(targets);
      }
      return;
    }

    // Delete selected nodes / edges
    if (e.key === "Delete" || e.key === "Backspace") {
      const nodeTargets =
        selectedFlowIds.length > 0
          ? selectedFlowIds
          : selectedId && !selectedId.startsWith("sg:")
            ? [selectedId]
            : [];
      if (nodeTargets.length > 0 || selectedEdges.length > 0) {
        e.preventDefault();
        onDeleteItems(nodeTargets, selectedEdges);
      }
      return;
    }

    // Enter drills into selected Subgraph node
    if (e.key === "Enter" && !mod && !e.altKey) {
      const targetId = selectedVfsIds.length === 1 ? selectedVfsIds[0] : selectedId;
      if (targetId && !targetId.startsWith("sink:") && !targetId.startsWith("sg:")) {
        const scopeNodes = activeSubgraphDef ? activeSubgraphDef.nodes : doc.nodes;
        const spec = scopeNodes[targetId];
        const sgRef = spec?.kind === "subgraph" ? String(spec.params.subgraph ?? "") : "";
        if (sgRef && doc.subgraphs?.[sgRef]) {
          e.preventDefault();
          onEnterSubgraph(sgRef);
        }
      }
      return;
    }

    // Shift+A opens Quick Add at canvas center
    if (e.shiftKey && !mod && !e.altKey && key === "a") {
      e.preventDefault();
      if (containerEl) {
        const rect = containerEl.getBoundingClientRect();
        openQuickAdd(rect.left + rect.width * 0.45, rect.top + rect.height * 0.35);
      }
      return;
    }

    // Single-key view utilities: F (Fit View), L (Auto Layout)
    if (!mod && !e.altKey && !e.shiftKey) {
      if (key === "f") {
        e.preventDefault();
        fitCanvas(200);
      } else if (key === "l") {
        e.preventDefault();
        handleAutoLayout();
      }
    }
  }
</script>

<svelte:window onkeydown={handleCanvasKeyDown} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  bind:this={containerEl}
  class={cn(
    "relative h-full w-full transition-[box-shadow]",
    draggingKind && "ring-2 ring-inset ring-ring/45",
  )}
  ondblclick={handlePaneDoubleClick}
>
  <SvelteFlow
    bind:nodes
    bind:edges
    {nodeTypes}
    colorMode={dark ? "dark" : "light"}
    fitViewOptions={FIT_OPTS}
    minZoom={0.25}
    maxZoom={2}
    nodeDragThreshold={2}
    multiSelectionKey={["Shift", "Control", "Meta"]}
    selectionKey="Shift"
    deleteKey={null}
    {isValidConnection}
    onmoveend={(_ev, vp) => {
      if (lastScopeKey) savedViewports.set(lastScopeKey, vp);
    }}
    onconnect={handleConnect}
    onconnectstart={handleConnectStart}
    onconnectend={handleConnectEnd}
    onnodedragstart={handleNodeDragStart}
    onnodedragstop={handleNodeDragStop}
    onnodeclick={({ node }) => {
      closeContextMenu();
      if (node.id === "sg:inputs" || node.id === "sg:output") return;
      onSelect(node.id);
    }}
    onnodecontextmenu={({ node, event }) => handleNodeContextMenu(node, event)}
    onselectioncontextmenu={({ nodes: selNodes, event }) => {
      event.preventDefault();
      const ids = selNodes.map((n) => n.id).filter((id) => !id.startsWith("sg:"));
      if (ids.length > 0) {
        openContextMenu(event.clientX, event.clientY, buildMultiSelectionMenu(ids));
      }
    }}
    onedgecontextmenu={({ edge, event }) => handleEdgeContextMenu(edge, event)}
    onpaneclick={() => {
      closeContextMenu();
      if (performance.now() - quickAddOpenedAt >= 150) {
        closeQuickAdd();
      }
      onSelect(null);
    }}
    onpanecontextmenu={({ event }) => handlePaneContextMenu(event)}
    proOptions={{ hideAttribution: true }}
  >
    <Background gap={20} size={1.2} />
    <Controls position="bottom-left" showLock={false} />
    <MiniMap
      position="bottom-right"
      pannable
      zoomable
      nodeColor={(n) =>
        n.type === "sink"
          ? "#f59e0b"
          : n.type === "subgraph" || n.type === "boundary"
            ? "#8b5cf6"
            : (n.data as VfsNodeData)?.category === "source"
              ? "#10b981"
              : "#6366f1"}
    />

    <Panel position="top-left">
      <div class="flex flex-wrap items-center gap-2">
        <!-- Breadcrumbs when drilled into a Subgraph -->
        {#if subgraphStack.length > 0}
          <div class="flex items-center gap-0.5 rounded-lg border border-violet-500/40 bg-card/95 px-2 py-1 text-xs shadow-sm backdrop-blur-xs">
            <button
              type="button"
              onclick={() => onNavigateBreadcrumb(0)}
              class="rounded px-1.5 py-0.5 font-medium text-muted-foreground hover:bg-accent hover:text-foreground cursor-pointer"
            >
              Root
            </button>
            {#each subgraphStack as sg, idx (sg + idx)}
              <ChevronRight class="h-3.5 w-3.5 text-muted-foreground/60" />
              <button
                type="button"
                onclick={() => onNavigateBreadcrumb(idx + 1)}
                class={cn(
                  "inline-flex items-center gap-1 rounded px-1.5 py-0.5 font-mono transition-colors cursor-pointer",
                  idx === subgraphStack.length - 1
                    ? "font-semibold text-violet-600 dark:text-violet-400"
                    : "text-muted-foreground hover:bg-accent hover:text-foreground",
                )}
              >
                <Box class="h-3 w-3" />
                {sg}
              </button>
            {/each}
          </div>
        {/if}

        <!-- Main Canvas Utility Pill -->
        <div class="flex items-center gap-1 rounded-lg border border-border bg-card/95 p-1 shadow-sm backdrop-blur-xs">
          <Button
            variant="ghost"
            size="xs"
            onclick={(e) => openQuickAdd(e.clientX, e.clientY + 28)}
            title="Add node or mount (Shift+A or double-click canvas)"
          >
            <Plus class="h-3.5 w-3.5" />
            Add
          </Button>
          <div class="h-4 w-px bg-border"></div>
          <Button
            variant="ghost"
            size="icon-xs"
            disabled={!canUndo}
            onclick={onUndo}
            title="Undo (Ctrl+Z)"
          >
            <Undo2 class="h-3.5 w-3.5" />
          </Button>
          <Button
            variant="ghost"
            size="icon-xs"
            disabled={!canRedo}
            onclick={onRedo}
            title="Redo (Ctrl+Shift+Z)"
          >
            <Redo2 class="h-3.5 w-3.5" />
          </Button>
          <div class="h-4 w-px bg-border"></div>
          <Button variant="ghost" size="xs" onclick={handleAutoLayout} title="Auto arrange layout (L)">
            <LayoutGrid class="h-3.5 w-3.5" />
            Layout
          </Button>
          <Button
            variant="ghost"
            size="xs"
            onclick={() => fitCanvas(200)}
            title="Fit graph in view (F)"
          >
            <Maximize2 class="h-3.5 w-3.5" />
            Fit
          </Button>

          {#if selectedVfsIds.length >= 1}
            <div class="h-4 w-px bg-border"></div>
            <Button
              variant="secondary"
              size="xs"
              onclick={() => onPackSelected(selectedVfsIds)}
              title="Pack selected node(s) into a reusable Subgraph (Ctrl+G)"
              class="text-violet-700 dark:text-violet-300"
            >
              <PackagePlus class="h-3.5 w-3.5" />
              Pack Subgraph{selectedVfsIds.length > 1 ? ` (${selectedVfsIds.length})` : ""}
            </Button>
          {/if}
        </div>
      </div>
    </Panel>
  </SvelteFlow>

  {#if quickAddOpen}
    <div
      bind:this={quickAddEl}
      class="fixed z-50 w-66 overflow-hidden rounded-xl border border-border bg-popover text-popover-foreground shadow-xl"
      style={`left: ${quickAddScreen.x}px; top: ${quickAddScreen.y}px;`}
    >
      {#if quickAddLink}
        <div class="flex items-center justify-between gap-2 border-b border-border/70 bg-muted/50 px-2.5 py-1.5 text-[10.5px] font-medium text-foreground">
          <span class="truncate font-mono">{describePendingLink(quickAddLink)}</span>
          <span class="shrink-0 text-[10px] text-muted-foreground">Esc to cancel</span>
        </div>
      {/if}
      <div class="flex items-center gap-2 border-b border-border px-2.5 py-2">
        <Search class="h-3.5 w-3.5 text-muted-foreground" />
        <input
          bind:this={quickInputEl}
          bind:value={quickSearch}
          placeholder={quickAddLink ? "Search compatible node..." : "Add node or subgraph..."}
          onkeydown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              closeQuickAdd();
            } else if (e.key === "ArrowDown" && quickAvailableIndices.length > 0) {
              e.preventDefault();
              const pos = quickAvailableIndices.indexOf(quickHighlightIdx);
              quickHighlightIdx =
                quickAvailableIndices[(pos + 1) % quickAvailableIndices.length];
            } else if (e.key === "ArrowUp" && quickAvailableIndices.length > 0) {
              e.preventDefault();
              const pos = quickAvailableIndices.indexOf(quickHighlightIdx);
              quickHighlightIdx =
                quickAvailableIndices[
                  (pos - 1 + quickAvailableIndices.length) % quickAvailableIndices.length
                ];
            } else if (e.key === "Enter" && quickHighlightIdx >= 0) {
              e.preventDefault();
              const chosen = quickFlatItems[quickHighlightIdx];
              if (chosen?.available) {
                pickQuickKind(chosen.kind, chosen.subgraphDefId);
              }
            }
          }}
          class="w-full bg-transparent text-xs outline-none placeholder:text-muted-foreground"
        />
      </div>
      <div class="max-h-72 overflow-y-auto p-1">
        {#if filteredSubgraphDefs.length > 0}
          <div class="px-2 pb-1 pt-2 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
            Subgraphs
          </div>
          {#each filteredSubgraphDefs as sgId (sgId)}
            {@const flatIdx = quickIndexByKey.get(`sg:${sgId}`) ?? -1}
            <button
              type="button"
              onmouseenter={() => (quickHighlightIdx = flatIdx)}
              onclick={() => pickQuickKind("subgraph", sgId)}
              class={cn(
                "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs transition-colors cursor-pointer",
                quickHighlightIdx === flatIdx ? "bg-accent" : "hover:bg-accent",
              )}
            >
              <span class="flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-violet-500/12">
                <NodeKindIcon kind="subgraph" colored class="h-3.5 w-3.5" />
              </span>
              <div class="min-w-0">
                <div class="truncate font-mono font-medium text-foreground">{sgId}</div>
                <div class="text-[10px] text-muted-foreground">Subgraph macro</div>
              </div>
            </button>
          {/each}
        {/if}

        {#each ["source", "operator", "sink"] as const as cat}
          {@const items = filteredCatalog.filter((m) => m.category === cat)}
          {#if items.length > 0}
            <div class="px-2 pb-1 pt-2 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
              {cat === "source" ? "Sources" : cat === "operator" ? "Operators" : "Mounts (Sinks)"}
            </div>
            {#each items as item (item.kind)}
              {@const avail = isKindAvailable(item, platform, nodeKinds, sinkKinds)}
              {@const flatIdx = quickIndexByKey.get(item.kind) ?? -1}
              <button
                type="button"
                disabled={!avail.available}
                onmouseenter={() => avail.available && (quickHighlightIdx = flatIdx)}
                onclick={() => pickQuickKind(item.kind)}
                class={cn(
                  "flex w-full items-center justify-between rounded-md px-2 py-1.5 text-left text-xs transition-colors",
                  avail.available
                    ? cn("cursor-pointer", quickHighlightIdx === flatIdx ? "bg-accent" : "hover:bg-accent")
                    : "opacity-45 cursor-not-allowed",
                )}
              >
                <div class="flex min-w-0 items-center gap-2">
                  <span class="flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-muted">
                    <NodeKindIcon kind={item.kind} colored class="h-3.5 w-3.5" />
                  </span>
                  <div class="min-w-0">
                    <div class="font-medium text-foreground">{item.label}</div>
                    <div class="truncate text-[10px] text-muted-foreground">{item.kind}</div>
                  </div>
                </div>
                {#if !avail.available && avail.reason}
                  <span class="ml-2 shrink-0 text-[10px] text-muted-foreground">{avail.reason}</span>
                {/if}
              </button>
            {/each}
          {/if}
        {/each}
        {#if filteredCatalog.length === 0 && filteredSubgraphDefs.length === 0}
          <div class="px-3 py-6 text-center text-xs text-muted-foreground">
            No matching nodes
          </div>
        {/if}
      </div>
    </div>
  {/if}

  <ContextMenu
    open={ctxMenu.open}
    x={ctxMenu.x}
    y={ctxMenu.y}
    items={ctxMenu.items}
    onClose={closeContextMenu}
  />
</div>
