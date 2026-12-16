<script lang="ts">
  import { DropdownMenu as Menu } from "bits-ui";
  import type { Edge } from "@xyflow/svelte";
  import { toast } from "svelte-sonner";
  import {
    AlertCircle,
    AlertTriangle,
    ArrowUpRight,
    Blocks,
    Box,
    Check,
    CheckCircle2,
    Code2,
    Copy,
    Download,
    ExternalLink,
    Folder,
    Layers,
    MoreHorizontal,
    Package,
    PanelLeftClose,
    PanelLeftOpen,
    Play,
    Plus,
    Radio,
    RotateCcw,
    Save,
    Search,
    SlidersHorizontal,
    Sparkles,
    Square,
    Trash2,
    Workflow,
    X,
    Zap,
  } from "@lucide/svelte";
  import NodeKindIcon from "$lib/components/NodeKindIcon.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import Switch from "$lib/components/ui/Switch.svelte";
  import DropdownMenu from "$lib/components/ui/DropdownMenu.svelte";
  import AlertDialog from "$lib/components/ui/AlertDialog.svelte";
  import ContextMenu, { type ContextMenuItem } from "$lib/components/ui/ContextMenu.svelte";
  import FlowCanvas from "./FlowCanvas.svelte";
  import InspectorPanel from "./InspectorPanel.svelte";
  import TomlEditor from "./TomlEditor.svelte";
  import NewGraphDialog from "./NewGraphDialog.svelte";
  import {
    api,
    type GraphDoc,
    type GraphSummary,
    type HealthResponse,
    type NodePos,
  } from "$lib/api";
  import {
    autoLayoutSubgraph,
    cloneDoc,
    collectGraphIssues,
    connectEdgeInScope,
    deleteFlowItemFromScope,
    disconnectEdgeInScope,
    duplicateFlowItemsInScope,
    generateUniqueId,
    getNodeCatalog,
    getNodeMeta,
    isKindAvailable,
    packNodesIntoSubgraph,
    removeSubgraphPortInDoc,
    unpackSubgraphInstance,
    type GraphIssue,
    type PendingLink,
  } from "$lib/schema";
  import { GRAPH_TEMPLATES } from "$lib/templates";
  import { cn, copyToClipboard } from "$lib/utils";

  interface TabDraft {
    name: string;
    serverToml: string;
    toml: string;
    doc: GraphDoc | null;
    exclusiveNodes: Record<string, string>;
    dirty: boolean;
    diskChanged: boolean;
    valid: boolean;
    error: string | null;
    errorNode: string | null;
    selectedFlowId: string | null;
    subgraphStack: string[];
    undoStack: GraphDoc[];
    redoStack: GraphDoc[];
    mode: "canvas" | "toml";
  }

  interface Props {
    active: boolean;
    graphs: GraphSummary[];
    health: HealthResponse | null;
    dark: boolean;
    onRefreshGraphs: () => Promise<void>;
    onOpenInCommander: (graphName: string, nodeId: string, upstreamId: string | null) => void;
    activeGraphName?: string | null;
  }

  let {
    active,
    graphs,
    health,
    dark,
    onRefreshGraphs,
    onOpenInCommander,
    activeGraphName = $bindable(null),
  }: Props = $props();

  let drawerOpen = $state(true);
  let drawerTab = $state<"graphs" | "nodes">("graphs");
  let rightPanelOpen = $state(false);
  let rightTab = $state<"properties" | "issues">("properties");
  let hoveredIssueFlowId = $state<string | null>(null);
  let graphFilter = $state<"all" | "active">("all");
  let graphSearch = $state("");
  let nodeSearch = $state("");

  let openTabs = $state<string[]>([]);
  let tabStripEl: HTMLDivElement | null = $state(null);
  let tabDrag = $state<{ name: string; offsetX: number } | null>(null);
  let suppressTabClick = false;
  let drafts = $state<Record<string, TabDraft>>({});
  let newGraphOpen = $state(false);
  let deleteConfirmTarget = $state<string | null>(null);
  let discardTabTarget = $state<string | null>(null);
  let busy = $state(false);
  let copiedKey = $state<string | null>(null);
  let graphCtxMenu = $state<{ open: boolean; x: number; y: number; items: ContextMenuItem[] }>({
    open: false,
    x: 0,
    y: 0,
    items: [],
  });
  let flowCanvasRef = $state<{
    dropPointToFlow: (x: number, y: number) => NodePos | null;
    viewportCenterFlow: (offsetIndex?: number) => NodePos;
    focusNode: (flowId: string) => void;
  } | null>(null);

  // Smooth custom pointer-based palette drag (replaces clunky browser HTML5 drag ghost!)
  let paletteDrag = $state<{
    kind: string;
    label: string;
    category: "source" | "operator" | "sink" | "subgraph";
    subgraphDefId?: string;
    x: number;
    y: number;
    overCanvas: boolean;
  } | null>(null);
  let clickAddCounter = 0;

  function startTabPointerDrag(tabName: string, e: PointerEvent) {
    if (e.button !== 0) return;
    const target = e.target as HTMLElement | null;
    if (target?.closest("button")) return;

    openGraphTab(tabName);

    let anchorX = e.clientX;
    let dragging = false;

    const onMove = (ev: PointerEvent) => {
      const dx = ev.clientX - anchorX;
      if (!dragging) {
        if (Math.abs(dx) < 5) return;
        dragging = true;
        suppressTabClick = true;
        document.body.style.userSelect = "none";
        document.body.style.cursor = "grabbing";
      }

      if (tabStripEl && dx !== 0) {
        const dir = dx > 0 ? 1 : -1;
        const curIdx = openTabs.indexOf(tabName);
        const nextIdx = curIdx + dir;
        if (curIdx >= 0 && nextIdx >= 0 && nextIdx < openTabs.length) {
          const neighbor = tabStripEl.querySelectorAll<HTMLElement>("[data-graph-tab]")[nextIdx];
          if (neighbor) {
            const rect = neighbor.getBoundingClientRect();
            const crossed =
              dir > 0
                ? ev.clientX > rect.left + rect.width / 2
                : ev.clientX < rect.left + rect.width / 2;
            if (crossed) {
              const reordered = [...openTabs];
              [reordered[curIdx], reordered[nextIdx]] = [reordered[nextIdx], reordered[curIdx]];
              openTabs = reordered;
              anchorX += dir * (rect.width + 4);
            }
          }
        }
      }

      tabDrag = { name: tabName, offsetX: ev.clientX - anchorX };
    };

    const cleanup = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", cleanup);
      window.removeEventListener("pointercancel", cleanup);
      document.body.style.userSelect = "";
      document.body.style.cursor = "";
      tabDrag = null;
      if (dragging) {
        queueMicrotask(() => {
          suppressTabClick = false;
        });
      }
    };

    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", cleanup);
    window.addEventListener("pointercancel", cleanup);
  }

  function startPalettePointerDrag(
    e: PointerEvent,
    item: {
      kind: string;
      label: string;
      category: "source" | "operator" | "sink" | "subgraph";
      subgraphDefId?: string;
    },
  ) {
    if (e.button !== 0 || !activeDraft?.doc) return;
    e.preventDefault();
    const startX = e.clientX;
    const startY = e.clientY;
    let dragging = false;

    const onMove = (ev: PointerEvent) => {
      if (!dragging) {
        if (Math.hypot(ev.clientX - startX, ev.clientY - startY) < 5) return;
        dragging = true;
        document.body.style.userSelect = "none";
        document.body.style.cursor = "grabbing";
      }
      const overCanvas = flowCanvasRef?.dropPointToFlow(ev.clientX, ev.clientY) !== null;
      paletteDrag = {
        kind: item.kind,
        label: item.label,
        category: item.category,
        subgraphDefId: item.subgraphDefId,
        x: ev.clientX,
        y: ev.clientY,
        overCanvas,
      };
    };

    const cleanup = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      document.body.style.userSelect = "";
      document.body.style.cursor = "";
      paletteDrag = null;
    };

    const onUp = (ev: PointerEvent) => {
      const wasDragging = dragging;
      cleanup();
      if (wasDragging) {
        const dropPos = flowCanvasRef?.dropPointToFlow(ev.clientX, ev.clientY);
        if (dropPos) {
          handleAddKind(item.kind, dropPos, item.subgraphDefId);
        }
      } else {
        const pos = flowCanvasRef?.viewportCenterFlow(clickAddCounter++) ?? { x: 180, y: 140 };
        handleAddKind(item.kind, pos, item.subgraphDefId);
      }
    };

    const onCancel = () => cleanup();

    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
  }

  let validateTimer: ReturnType<typeof setTimeout> | null = null;

  const activeDraft = $derived(activeGraphName ? drafts[activeGraphName] ?? null : null);
  const activeSummary = $derived(
    activeGraphName ? graphs.find((g) => g.name === activeGraphName) ?? null : null,
  );
  const activeSubgraphStack = $derived.by(() => {
    if (!activeDraft?.doc) return [] as string[];
    const sgs = activeDraft.doc.subgraphs ?? {};
    return activeDraft.subgraphStack.filter((id) => Boolean(sgs[id]));
  });
  const activeSubgraphId = $derived(
    activeSubgraphStack.length > 0 ? activeSubgraphStack[activeSubgraphStack.length - 1] : null,
  );
  const isActiveRunning = $derived(
    activeSummary?.status === "running" || activeSummary?.status === "partial",
  );
  const hasSinks = $derived(
    Boolean(activeDraft?.doc && Object.keys(activeDraft.doc.sinks).length > 0),
  );
  const activeIssues = $derived.by(() =>
    activeDraft
      ? collectGraphIssues(
          activeDraft.doc,
          activeDraft.valid ? null : activeDraft.error,
          activeDraft.valid ? null : activeDraft.errorNode,
          activeSummary?.sinks ?? [],
        )
      : [],
  );
  const activeHardErrors = $derived(
    activeIssues.filter((i) => i.severity === "error").length,
  );
  const hasInspectableSelection = $derived(
    Boolean(
      activeGraphName &&
        activeDraft?.mode === "canvas" &&
        activeDraft.doc &&
        activeDraft.selectedFlowId &&
        !activeDraft.selectedFlowId.startsWith("sg:"),
    ),
  );
  const highlightedIssueIds = $derived.by(() => {
    const ids = new Set<string>();
    if (!rightPanelOpen || rightTab !== "issues") return ids;
    if (hoveredIssueFlowId) {
      ids.add(hoveredIssueFlowId);
      return ids;
    }
    for (const issue of activeIssues) {
      if (!issue.flowId) continue;
      if ((issue.subgraphId ?? null) === activeSubgraphId) {
        ids.add(issue.flowId);
      }
    }
    return ids;
  });

  function openIssuesAndFocus(issues: GraphIssue[] = activeIssues) {
    rightPanelOpen = true;
    rightTab = "issues";
    const first = issues[0];
    if (first) {
      focusIssue(first);
    }
  }

  function focusIssue(issue: GraphIssue) {
    if (!activeGraphName || !activeDraft) return;
    if (issue.scope === "toml") {
      drafts[activeGraphName] = { ...activeDraft, mode: "toml" };
      return;
    }
    const nextStack = issue.subgraphId ? [issue.subgraphId] : [];
    const nextSel =
      issue.flowId && !issue.flowId.startsWith("sg:")
        ? issue.flowId
        : activeDraft.selectedFlowId;
    drafts[activeGraphName] = {
      ...activeDraft,
      mode: "canvas",
      subgraphStack: nextStack,
      selectedFlowId: nextSel,
    };
    if (issue.flowId) {
      const targetId = issue.flowId;
      queueMicrotask(() => flowCanvasRef?.focusNode(targetId));
    }
  }

  // Open the first graph automatically when graphs arrive and nothing is open yet.
  $effect(() => {
    const names = new Set(graphs.map((g) => g.name));
    // Drop tabs for deleted graphs (unless currently dirty).
    const pruned = openTabs.filter((t) => names.has(t) || drafts[t]?.dirty);
    if (pruned.length !== openTabs.length) {
      openTabs = pruned;
    }
    if (!activeGraphName && graphs.length > 0) {
      const preferred =
        graphs.find((g) => g.status === "running" || g.status === "partial")?.name ??
        graphs[0].name;
      openGraphTab(preferred);
    } else if (activeGraphName && !names.has(activeGraphName) && !drafts[activeGraphName]?.dirty) {
      activeGraphName = openTabs[0] ?? graphs[0]?.name ?? null;
    }
  });

  /** Called by parent when SSE pushes `state` change (external file edit or unmount). */
  export async function syncExternalState() {
    for (const tabName of openTabs) {
      const existing = drafts[tabName];
      if (!existing) continue;
      try {
        const detail = await api.getGraph(tabName);
        if (detail.toml !== existing.serverToml) {
          if (existing.dirty) {
            drafts[tabName] = { ...existing, diskChanged: true };
          } else {
            drafts[tabName] = {
              ...existing,
              serverToml: detail.toml,
              toml: detail.toml,
              doc: detail.doc,
              exclusiveNodes: detail.exclusive_nodes,
              diskChanged: false,
              valid: !detail.summary.error,
              error: detail.summary.error,
              errorNode: null,
            };
          }
        }
      } catch {
        // graph may have been deleted externally
      }
    }
  }

  async function openGraphTab(name: string) {
    if (!openTabs.includes(name)) {
      openTabs = [...openTabs, name];
    }
    activeGraphName = name;
    if (!drafts[name]) {
      await loadGraphFromServer(name);
    }
  }

  async function loadGraphFromServer(name: string) {
    try {
      const detail = await api.getGraph(name);
      const val = await api.validateToml(detail.toml);
      const loadedDoc = val.doc ?? detail.doc;
      const prevStack = drafts[name]?.subgraphStack ?? [];
      const validStack = loadedDoc
        ? prevStack.filter((id) => Boolean(loadedDoc.subgraphs?.[id]))
        : [];
      drafts[name] = {
        name,
        serverToml: detail.toml,
        toml: detail.toml,
        doc: loadedDoc,
        exclusiveNodes: val.exclusive_nodes ?? detail.exclusive_nodes,
        dirty: false,
        diskChanged: false,
        valid: val.ok,
        error: val.error,
        errorNode: val.error_node,
        selectedFlowId: drafts[name]?.selectedFlowId ?? null,
        subgraphStack: validStack,
        undoStack: [],
        redoStack: [],
        mode: drafts[name]?.mode ?? "canvas",
      };
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    }
  }

  const hasAnyDirtyDraft = $derived(Object.values(drafts).some((d) => d.dirty));

  $effect(() => {
    if (!hasAnyDirtyDraft) return;
    const onBeforeUnload = (e: BeforeUnloadEvent) => {
      e.preventDefault();
      e.returnValue = "";
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  });

  function closeTab(name: string, e?: MouseEvent, force = false) {
    e?.stopPropagation();
    if (!force && drafts[name]?.dirty) {
      discardTabTarget = name;
      return;
    }
    const idx = openTabs.indexOf(name);
    openTabs = openTabs.filter((t) => t !== name);
    const next = { ...drafts };
    delete next[name];
    drafts = next;
    if (activeGraphName === name) {
      activeGraphName = openTabs[Math.max(0, idx - 1)] ?? null;
    }
  }

  function scheduleValidateToml(name: string, rawToml: string) {
    if (validateTimer) clearTimeout(validateTimer);
    validateTimer = setTimeout(async () => {
      try {
        const res = await api.validateToml(rawToml);
        const cur = drafts[name];
        if (!cur || cur.toml !== rawToml) return;
        drafts[name] = {
          ...cur,
          valid: res.ok,
          error: res.error,
          errorNode: res.error_node,
          doc: res.doc ?? cur.doc,
          exclusiveNodes: res.exclusive_nodes,
        };
      } catch {
        // ignore transient errors
      }
    }, 220);
  }

  async function handleDocMutation(nextDoc: GraphDoc, opts: { pushHistory?: boolean } = {}) {
    if (!activeGraphName) return;
    const name = activeGraphName;
    const cur = drafts[name];
    if (!cur) return;

    const pushHistory = opts.pushHistory !== false;
    const nextUndo =
      pushHistory && cur.doc
        ? [...cur.undoStack.slice(-39), cloneDoc(cur.doc)]
        : cur.undoStack;

    drafts[name] = {
      ...cur,
      doc: nextDoc,
      dirty: true,
      undoStack: nextUndo,
      redoStack: pushHistory ? [] : cur.redoStack,
    };

    try {
      const { toml } = await api.renderToml(nextDoc);
      const latest = drafts[name];
      if (!latest) return;
      drafts[name] = { ...latest, toml, dirty: toml !== latest.serverToml };
      scheduleValidateToml(name, toml);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    }
  }

  async function applyHistoryStep(dir: "undo" | "redo") {
    if (!activeGraphName) return;
    const cur = drafts[activeGraphName];
    const fromStack = dir === "undo" ? cur?.undoStack : cur?.redoStack;
    if (!cur || !fromStack || fromStack.length === 0 || !cur.doc) return;

    const targetDoc = fromStack[fromStack.length - 1];
    const popped = fromStack.slice(0, -1);
    const otherStack = [
      ...(dir === "undo" ? cur.redoStack : cur.undoStack).slice(-39),
      cloneDoc(cur.doc),
    ];
    const validStack = cur.subgraphStack.filter((id) => Boolean(targetDoc.subgraphs?.[id]));

    drafts[activeGraphName] = {
      ...cur,
      doc: targetDoc,
      dirty: true,
      subgraphStack: validStack,
      undoStack: dir === "undo" ? popped : otherStack,
      redoStack: dir === "undo" ? otherStack : popped,
    };
    try {
      const { toml } = await api.renderToml(targetDoc);
      const latest = drafts[activeGraphName];
      if (!latest) return;
      drafts[activeGraphName] = { ...latest, toml, dirty: toml !== latest.serverToml };
      scheduleValidateToml(activeGraphName, toml);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    }
  }

  function handleDuplicateItems(flowIds: string[]) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const { doc: nextDoc, newFlowIds } = duplicateFlowItemsInScope(
      activeDraft.doc,
      activeSubgraphId,
      flowIds,
    );
    if (newFlowIds.length === 0) return;
    handleDocMutation(nextDoc);
    drafts[activeGraphName] = {
      ...drafts[activeGraphName],
      selectedFlowId: newFlowIds[newFlowIds.length - 1],
    };
  }

  function handleSetSubgraphOutput(nodeId: string) {
    if (!activeDraft?.doc || !activeSubgraphId) return;
    const next = cloneDoc(activeDraft.doc);
    if (!next.subgraphs[activeSubgraphId]?.nodes[nodeId]) return;
    next.subgraphs[activeSubgraphId].output = nodeId;
    handleDocMutation(next);
    toast.success(`Set '${nodeId}' as subgraph output`);
  }

  async function duplicateGraphByName(name: string) {
    try {
      const toml = drafts[name]?.toml ?? (await api.getGraph(name)).toml;
      const existing = graphs.map((g) => g.name);
      const copyName = generateUniqueId(
        `${name}-copy`,
        Object.fromEntries(existing.map((k) => [k, true])),
      );
      await createGraph(copyName, toml);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    }
  }

  async function exportGraphTomlByName(name: string) {
    try {
      const toml = drafts[name]?.toml ?? (await api.getGraph(name)).toml;
      const blob = new Blob([toml], { type: "text/plain;charset=utf-8" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `${name}.toml`;
      a.click();
      URL.revokeObjectURL(url);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    }
  }

  function openGraphContextMenu(g: GraphSummary, e: MouseEvent) {
    e.preventDefault();
    const running = g.status === "running" || g.status === "partial";
    const items: ContextMenuItem[] = [{ type: "label", label: g.name }];
    if (g.sinks.length > 0) {
      items.push(
        running
          ? {
              id: "g-stop",
              label: "Unmount all",
              icon: Square,
              disabled: busy,
              onSelect: () => stopGraph(g.name),
            }
          : {
              id: "g-start",
              label: "Mount",
              icon: Play,
              disabled: busy,
              onSelect: () => startGraph(g.name),
            },
      );
    }
    items.push(
      {
        id: "g-open",
        label: "Open in tab",
        icon: Workflow,
        onSelect: () => openGraphTab(g.name),
      },
      { type: "separator" },
      {
        id: "g-dup",
        label: "Duplicate graph",
        icon: Copy,
        onSelect: () => duplicateGraphByName(g.name),
      },
      {
        id: "g-export",
        label: "Export .toml",
        icon: Download,
        onSelect: () => exportGraphTomlByName(g.name),
      },
      { type: "separator" },
      {
        id: "g-del",
        label: "Delete graph",
        icon: Trash2,
        destructive: true,
        onSelect: () => (deleteConfirmTarget = g.name),
      },
    );
    graphCtxMenu = { open: true, x: e.clientX, y: e.clientY, items };
  }

  function handleWorkspaceKeyDown(e: KeyboardEvent) {
    if (!active) return;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
      e.preventDefault();
      if (activeDraft?.dirty && !busy) {
        saveActive({ reload: isActiveRunning && activeDraft.valid });
      }
    }
  }

  function handleTomlEdit(nextToml: string) {
    if (!activeGraphName) return;
    const name = activeGraphName;
    const cur = drafts[name];
    if (!cur) return;
    drafts[name] = {
      ...cur,
      toml: nextToml,
      dirty: nextToml !== cur.serverToml,
    };
    scheduleValidateToml(name, nextToml);
  }

  async function switchMode(targetMode: "canvas" | "toml") {
    if (!activeGraphName || !activeDraft) return;
    if (activeDraft.mode === targetMode) return;
    if (targetMode === "canvas") {
      // Ensure TOML parses cleanly before switching back to Canvas
      const res = await api.validateToml(activeDraft.toml);
      if (!res.doc) {
        drafts[activeGraphName] = {
          ...activeDraft,
          valid: false,
          error: res.error ?? "Fix TOML syntax error before returning to Canvas.",
          errorNode: res.error_node,
        };
        toast.error("Fix TOML syntax error before switching back to Canvas");
        return;
      }
      drafts[activeGraphName] = {
        ...activeDraft,
        doc: res.doc,
        valid: res.ok,
        error: res.error,
        errorNode: res.error_node,
        exclusiveNodes: res.exclusive_nodes,
        mode: "canvas",
      };
    } else {
      drafts[activeGraphName] = { ...activeDraft, mode: "toml" };
    }
  }

  /** Layout changes (node drag / auto-layout) go through the same manual-save + undo flow as all other graph edits (ComfyUI paradigm). */
  function handleLayoutChange(positions: Record<string, NodePos>) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const sgId = activeSubgraphId;
    const next = cloneDoc(activeDraft.doc);
    if (sgId && next.subgraphs?.[sgId]) {
      next.subgraphs[sgId].ui = positions;
    } else {
      next.ui = positions;
    }
    handleDocMutation(next);
  }

  function handleAddKind(
    kind: string,
    pos?: NodePos,
    subgraphDefId?: string,
    linkFrom?: PendingLink,
  ) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const sgId = activeSubgraphId;
    const meta = getNodeMeta(kind);
    if (sgId && meta.category === "sink") return;

    let next = cloneDoc(activeDraft.doc);
    const scopeNodes = sgId ? next.subgraphs[sgId]?.nodes : next.nodes;
    const scopeUi = sgId ? next.subgraphs[sgId]?.ui : next.ui;
    if (!scopeNodes || !scopeUi) return;

    const dropPos = pos ?? {
      x: 160 + Object.keys(scopeNodes).length * 40,
      y: 120 + Object.keys(scopeNodes).length * 30,
    };

    let createdFlowId: string;
    let defaultTargetHandle: string | null = null;

    if (kind === "subgraph") {
      if (!subgraphDefId || !next.subgraphs[subgraphDefId]) return;
      if (sgId && subgraphDefId === sgId) {
        toast.error("Cannot place a subgraph inside itself.");
        return;
      }
      const def = next.subgraphs[subgraphDefId];
      const nid = generateUniqueId(subgraphDefId, scopeNodes);
      scopeNodes[nid] = {
        kind: "subgraph",
        params: { subgraph: subgraphDefId },
      };
      scopeUi[nid] = dropPos;
      createdFlowId = nid;
      if (def.inputs.length > 0) {
        defaultTargetHandle = `port:${def.inputs[0]}`;
      }
    } else if (meta.category === "sink") {
      const sid = generateUniqueId(kind, next.sinks);
      next.sinks[sid] = {
        kind,
        root: "",
        params: JSON.parse(JSON.stringify(meta.defaults)),
      };
      createdFlowId = `sink:${sid}`;
      next.ui[createdFlowId] = dropPos;
      defaultTargetHandle = "root";
    } else {
      const nid = generateUniqueId(kind, scopeNodes);
      const params = JSON.parse(JSON.stringify(meta.defaults)) as Record<string, unknown>;
      scopeNodes[nid] = { kind, params };
      scopeUi[nid] = dropPos;
      createdFlowId = nid;
      if (meta.portModel === "single") defaultTargetHandle = "input";
      else if (meta.portModel === "overlay") defaultTargetHandle = "layers";
      else if (meta.portModel === "combine") defaultTargetHandle = "mounts";
    }

    // Only auto-wire when created explicitly via dragging a wire from a handle onto empty canvas.
    if (linkFrom) {
      if (linkFrom.handleType === "source" && defaultTargetHandle) {
        next = connectEdgeInScope(
          next,
          sgId,
          linkFrom.nodeId,
          linkFrom.handleId,
          createdFlowId,
          defaultTargetHandle,
        );
      } else if (linkFrom.handleType === "target" && !createdFlowId.startsWith("sink:")) {
        next = connectEdgeInScope(
          next,
          sgId,
          createdFlowId,
          "vfs",
          linkFrom.nodeId,
          linkFrom.handleId,
        );
      }
    }

    handleDocMutation(next);
    drafts[activeGraphName] = { ...drafts[activeGraphName], selectedFlowId: createdFlowId };
  }

  function handleConnectEdge(
    source: string,
    sourceHandle: string | null | undefined,
    target: string,
    targetHandle: string | null | undefined,
  ) {
    if (!activeDraft?.doc) return;
    handleDocMutation(
      connectEdgeInScope(
        activeDraft.doc,
        activeSubgraphId,
        source,
        sourceHandle,
        target,
        targetHandle,
      ),
    );
  }

  function handleDeleteItems(nodeFlowIds: string[], delEdges: Edge[]) {
    if (!activeDraft?.doc) return;
    const sgId = activeSubgraphId;
    let next = activeDraft.doc;
    for (const edge of delEdges) {
      next = disconnectEdgeInScope(
        next,
        sgId,
        edge.source,
        edge.sourceHandle,
        edge.target,
        edge.targetHandle,
        typeof edge.label === "string" ? edge.label : undefined,
      );
    }
    for (const fid of nodeFlowIds) {
      next = deleteFlowItemFromScope(next, sgId, fid);
    }
    handleDocMutation(next);
    if (
      activeGraphName &&
      activeDraft.selectedFlowId &&
      nodeFlowIds.includes(activeDraft.selectedFlowId)
    ) {
      drafts[activeGraphName] = { ...drafts[activeGraphName], selectedFlowId: null };
    }
  }

  function handleEnterSubgraph(sgId: string) {
    if (!activeGraphName || !activeDraft?.doc?.subgraphs?.[sgId]) return;
    const curStack = activeSubgraphStack;
    const existingIdx = curStack.indexOf(sgId);
    const nextStack = existingIdx >= 0 ? curStack.slice(0, existingIdx + 1) : [...curStack, sgId];
    drafts[activeGraphName] = {
      ...activeDraft,
      subgraphStack: nextStack,
      selectedFlowId: null,
    };
  }

  function handleNavigateBreadcrumb(depth: number) {
    if (!activeGraphName || !activeDraft) return;
    drafts[activeGraphName] = {
      ...activeDraft,
      subgraphStack: activeSubgraphStack.slice(0, Math.max(0, depth)),
      selectedFlowId: null,
    };
  }

  function handleCreateEmptySubgraph() {
    if (!activeGraphName || !activeDraft?.doc) return;
    const next = cloneDoc(activeDraft.doc);
    const defId = generateUniqueId("pipeline", next.subgraphs);
    const starter = {
      inputs: ["in"],
      output: "filter",
      params: {},
      nodes: {
        filter: {
          kind: "filter",
          params: { input: "$in", ignore_os_junk: true },
        },
      },
      ui: {} as Record<string, NodePos>,
    };
    starter.ui = autoLayoutSubgraph(starter);
    next.subgraphs[defId] = starter;
    handleDocMutation(next);
    drafts[activeGraphName] = {
      ...drafts[activeGraphName],
      subgraphStack: [...activeSubgraphStack, defId],
      selectedFlowId: "filter",
    };
    toast.success(`Created subgraph '${defId}'`);
  }

  function handleDeleteSubgraphDef(defId: string) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const doc = activeDraft.doc;
    // Refuse if still referenced by any node at root or in another subgraph
    const refs: string[] = [];
    for (const [nid, spec] of Object.entries(doc.nodes)) {
      if (spec.kind === "subgraph" && spec.params.subgraph === defId) refs.push(nid);
    }
    for (const [otherSg, def] of Object.entries(doc.subgraphs ?? {})) {
      if (otherSg === defId) continue;
      for (const [nid, spec] of Object.entries(def.nodes)) {
        if (spec.kind === "subgraph" && spec.params.subgraph === defId) {
          refs.push(`${otherSg}/${nid}`);
        }
      }
    }
    if (refs.length > 0) {
      toast.error(`Subgraph '${defId}' is still used by: ${refs.join(", ")}`);
      return;
    }
    const next = cloneDoc(doc);
    delete next.subgraphs[defId];
    const nextStack = activeSubgraphStack.filter((s) => s !== defId);
    handleDocMutation(next);
    drafts[activeGraphName] = {
      ...drafts[activeGraphName],
      subgraphStack: nextStack,
      selectedFlowId: null,
    };
    toast.success(`Deleted subgraph '${defId}'`);
  }

  function handlePackSelected(selectedNodeIds: string[]) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const res = packNodesIntoSubgraph(activeDraft.doc, activeSubgraphId, selectedNodeIds);
    if (!res.ok) {
      toast.error(res.error);
      return;
    }
    handleDocMutation(res.doc);
    drafts[activeGraphName] = {
      ...drafts[activeGraphName],
      selectedFlowId: res.instanceId,
    };
    toast.success(`Packed ${selectedNodeIds.length} nodes into subgraph '${res.defId}'`);
  }

  function handleUnpackSubgraph(instId: string) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const res = unpackSubgraphInstance(activeDraft.doc, activeSubgraphId, instId);
    if (!res.ok) {
      toast.error(res.error);
      return;
    }
    handleDocMutation(res.doc);
    drafts[activeGraphName] = {
      ...drafts[activeGraphName],
      selectedFlowId: res.outputNodeId || null,
    };
    toast.success(`Unpacked '${instId}' in place`);
  }

  function handleAddSubgraphPort() {
    if (!activeDraft?.doc || !activeSubgraphId) return;
    const next = cloneDoc(activeDraft.doc);
    const def = next.subgraphs[activeSubgraphId];
    if (!def) return;
    let port = "in";
    let idx = 2;
    while (def.inputs.includes(port)) {
      port = `in_${idx++}`;
    }
    def.inputs = [...def.inputs, port];
    handleDocMutation(next);
  }

  function handleRemoveSubgraphPort(port: string) {
    if (!activeDraft?.doc || !activeSubgraphId) return;
    handleDocMutation(removeSubgraphPortInDoc(activeDraft.doc, activeSubgraphId, port));
  }

  async function saveActive(opts: { reload?: boolean; start?: boolean } = {}) {
    if (!activeGraphName || !activeDraft) return;
    if ((opts.reload || opts.start) && !activeDraft.valid) {
      openIssuesAndFocus();
      toast.error(
        activeIssues[0]?.message ?? activeDraft.error ?? "Resolve graph issues before mounting",
      );
      return;
    }
    const name = activeGraphName;
    const savedToml = activeDraft.toml;
    busy = true;
    try {
      await api.saveGraph(name, {
        toml: savedToml,
        reload: Boolean(opts.reload),
        start: Boolean(opts.start),
      });
      const cur = drafts[name];
      if (cur && cur.toml === savedToml) {
        // Update saved baseline in place: preserves undo stack and avoids header/canvas flicker.
        drafts[name] = {
          ...cur,
          serverToml: savedToml,
          dirty: false,
          diskChanged: false,
        };
      }
      await onRefreshGraphs();
      toast.success(
        opts.reload
          ? `Applied changes to '${name}'`
          : opts.start
            ? `Saved & mounted '${name}'`
            : `Saved '${name}'`,
      );
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  async function revertActive() {
    if (!activeGraphName) return;
    await loadGraphFromServer(activeGraphName);
    toast.info("Reverted unsaved changes");
  }

  async function startGraph(name: string, sinks: string[] = []) {
    if (name === activeGraphName && activeDraft && !activeDraft.valid) {
      openIssuesAndFocus();
      toast.error(
        activeIssues[0]?.message ?? activeDraft.error ?? "Resolve graph issues before mounting",
      );
      return;
    }
    busy = true;
    try {
      // If active graph has unsaved edits and user clicks Mount, save first cleanly.
      if (name === activeGraphName && activeDraft?.dirty && activeDraft.valid) {
        const savedToml = activeDraft.toml;
        await api.saveGraph(name, { toml: savedToml, start: sinks.length === 0 });
        if (sinks.length > 0) {
          await api.startGraph(name, sinks);
        }
        const cur = drafts[name];
        if (cur && cur.toml === savedToml) {
          drafts[name] = { ...cur, serverToml: savedToml, dirty: false, diskChanged: false };
        }
      } else {
        await api.startGraph(name, sinks);
      }
      await onRefreshGraphs();
      toast.success(sinks.length === 1 ? `Mounted '${sinks[0]}'` : `Mounted '${name}'`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  async function stopGraph(name: string, sink?: string) {
    busy = true;
    try {
      await api.stopGraph(name, sink);
      await onRefreshGraphs();
      toast.success(sink ? `Unmounted '${sink}'` : `Unmounted '${name}'`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  async function toggleAutostart(nextVal: boolean) {
    if (!activeGraphName || !activeDraft?.doc) return;
    const next = cloneDoc(activeDraft.doc);
    next.autostart = nextVal;
    busy = true;
    try {
      await api.saveGraph(activeGraphName, { doc: next, reload: false, start: false });
      await onRefreshGraphs();
      await loadGraphFromServer(activeGraphName);
      toast.success(nextVal ? "Enabled autostart on boot" : "Disabled autostart on boot");
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  async function createGraph(name: string, toml: string) {
    await api.saveGraph(name, { toml, start: false, reload: false });
    await onRefreshGraphs();
    await openGraphTab(name);
    toast.success(`Created graph '${name}'`);
  }

  async function confirmDeleteGraph() {
    if (!deleteConfirmTarget) return;
    const target = deleteConfirmTarget;
    busy = true;
    try {
      await api.deleteGraph(target);
      closeTab(target, undefined, true);
      await onRefreshGraphs();
      toast.success(`Deleted graph '${target}'`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
      deleteConfirmTarget = null;
    }
  }

  async function copyEndpoint(key: string, ep: string) {
    if (await copyToClipboard(ep)) {
      copiedKey = key;
      toast.success("Copied mount address");
      setTimeout(() => {
        if (copiedKey === key) copiedKey = null;
      }, 1400);
    }
  }

  // Sorted & filtered left-panel graphs: running first!
  const filteredGraphs = $derived.by(() => {
    const q = graphSearch.trim().toLowerCase();
    return [...graphs]
      .filter((g) => {
        if (graphFilter === "active" && g.status !== "running" && g.status !== "partial") {
          return false;
        }
        if (q && !g.name.toLowerCase().includes(q)) return false;
        return true;
      })
      .sort((a, b) => {
        const aActive = a.status === "running" || a.status === "partial" ? 0 : 1;
        const bActive = b.status === "running" || b.status === "partial" ? 0 : 1;
        return aActive - bActive || a.name.localeCompare(b.name);
      });
  });

  const activeCount = $derived(
    graphs.filter((g) => g.status === "running" || g.status === "partial").length,
  );

  const filteredSubgraphs = $derived.by(() => {
    if (!activeDraft?.doc?.subgraphs) return [] as [string, { inputs: string[]; nodes: Record<string, unknown>; params: Record<string, unknown> }][];
    const q = nodeSearch.trim().toLowerCase();
    return Object.entries(activeDraft.doc.subgraphs).filter(
      ([id]) => !q || id.toLowerCase().includes(q) || "subgraph".includes(q),
    );
  });

  const filteredPalette = $derived.by(() => {
    const q = nodeSearch.trim().toLowerCase();
    return getNodeCatalog().filter(
      (m) =>
        m.category !== "subgraph" &&
        (!activeSubgraphId || m.category !== "sink") &&
        (!q ||
          m.label.toLowerCase().includes(q) ||
          m.kind.toLowerCase().includes(q) ||
          m.description.toLowerCase().includes(q)),
    );
  });

  const selectedNodeSummary = $derived.by(() => {
    if (activeSubgraphId || !activeSummary || !activeDraft?.selectedFlowId) return null;
    if (activeDraft.selectedFlowId.startsWith("sink:") || activeDraft.selectedFlowId.startsWith("sg:")) {
      return null;
    }
    return activeSummary.nodes.find((n) => n.id === activeDraft.selectedFlowId) ?? null;
  });

  const nodeWritableMap = $derived.by(() => {
    const map: Record<string, boolean> = {};
    if (activeSummary) {
      for (const n of activeSummary.nodes) {
        map[n.id] = n.writable;
      }
    }
    return map;
  });
</script>

<svelte:window onkeydown={handleWorkspaceKeyDown} />

<div class="flex h-full min-h-0 w-full flex-col">
  <!-- Single unified 44px top header bar: Open Graph Tabs + Mode Toggle + Single Primary Action -->
  <header class="flex h-11 shrink-0 items-center justify-between gap-2 border-b border-border bg-card px-2">
    <div bind:this={tabStripEl} class="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto">
      <Button
        variant="ghost"
        size="icon-sm"
        onclick={() => (drawerOpen = !drawerOpen)}
        title={drawerOpen ? "Collapse sidebar panel" : "Expand sidebar panel"}
      >
        {#if drawerOpen}
          <PanelLeftClose class="h-4 w-4 text-muted-foreground" />
        {:else}
          <PanelLeftOpen class="h-4 w-4 text-muted-foreground" />
        {/if}
      </Button>

      <div class="mx-1 h-4 w-px shrink-0 bg-border"></div>

      {#each openTabs as tabName (tabName)}
        {@const sum = graphs.find((g) => g.name === tabName)}
        {@const d = drafts[tabName]}
        {@const active = activeGraphName === tabName}
        {@const running = sum?.status === "running" || sum?.status === "partial"}
        {@const isDraggingTab = tabDrag?.name === tabName}
        <div
          data-graph-tab={tabName}
          role="tab"
          tabindex="0"
          aria-selected={active}
          onpointerdown={(e) => startTabPointerDrag(tabName, e)}
          onclick={() => {
            if (!suppressTabClick) openGraphTab(tabName);
          }}
          onauxclick={(e) => {
            if (e.button === 1) {
              e.preventDefault();
              closeTab(tabName);
            }
          }}
          onkeydown={(e) => e.key === "Enter" && openGraphTab(tabName)}
          style={isDraggingTab ? `transform: translateX(${tabDrag!.offsetX}px);` : undefined}
          class={cn(
            "group relative flex h-8 max-w-44 shrink-0 cursor-pointer items-center gap-1.5 rounded-md px-2.5 text-xs select-none",
            isDraggingTab
              ? "z-10 bg-accent font-medium text-foreground shadow-sm ring-1 ring-ring/45 cursor-grabbing"
              : cn(
                  "transition-colors",
                  active
                    ? "bg-accent font-medium text-foreground"
                    : "text-muted-foreground hover:bg-accent/60 hover:text-foreground",
                ),
          )}
        >
          <span
            class={cn(
              "h-2 w-2 shrink-0 rounded-full",
              running
                ? "bg-emerald-500"
                : sum?.status === "failed"
                  ? "bg-destructive"
                  : "bg-muted-foreground/35",
            )}
          ></span>
          <span class="truncate font-mono">{tabName}</span>
          <button
            type="button"
            onclick={(e) => closeTab(tabName, e)}
            aria-label={`Close ${tabName}`}
            title={d?.dirty ? "Unsaved changes — click to close" : `Close ${tabName}`}
            class="relative ml-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded transition-colors hover:bg-background/80 cursor-pointer"
          >
            {#if d?.dirty}
              <span
                class="h-1.5 w-1.5 rounded-full bg-amber-500 transition-opacity group-hover:opacity-0"
              ></span>
            {/if}
            <X
              class={cn(
                "absolute h-3 w-3 transition-opacity",
                d?.dirty
                  ? "opacity-0 group-hover:opacity-100"
                  : active
                    ? "opacity-55 group-hover:opacity-100"
                    : "opacity-0 group-hover:opacity-100",
              )}
            />
          </button>
        </div>
      {/each}

      <Button
        variant="ghost"
        size="icon-xs"
        onclick={() => (newGraphOpen = true)}
        title="New Graph"
        class="shrink-0 text-muted-foreground"
      >
        <Plus class="h-3.5 w-3.5" />
      </Button>
    </div>

    <!-- Active Graph Controls -->
    {#if activeGraphName && activeDraft}
      <div class="flex shrink-0 items-center gap-1.5">
        <!-- Canvas | TOML segmented toggle -->
        <div class="flex items-center rounded-md border border-border bg-muted p-0.5">
          <button
            type="button"
            onclick={() => switchMode("canvas")}
            class={cn(
              "inline-flex h-6 items-center gap-1 rounded px-2 text-[11px] font-medium transition-colors cursor-pointer",
              activeDraft.mode === "canvas"
                ? "bg-card text-foreground shadow-xs dark:bg-secondary"
                : "text-foreground/65 hover:text-foreground",
            )}
          >
            <Workflow class="h-3 w-3" />
            Canvas
          </button>
          <button
            type="button"
            onclick={() => switchMode("toml")}
            class={cn(
              "inline-flex h-6 items-center gap-1 rounded px-2 text-[11px] font-medium transition-colors cursor-pointer",
              activeDraft.mode === "toml"
                ? "bg-card text-foreground shadow-xs dark:bg-secondary"
                : "text-foreground/65 hover:text-foreground",
            )}
          >
            <Code2 class="h-3 w-3" />
            TOML
          </button>
        </div>

        <div class="mx-0.5 h-4 w-px bg-border"></div>

        <!-- Single fixed-width primary mount action (no Save/Revert layout shift in header) -->
        {#if isActiveRunning && activeDraft.dirty}
          <Button
            size="sm"
            class="w-[96px]"
            disabled={busy}
            onclick={() => saveActive({ reload: true })}
            title="Save and hot-reload running mounts"
          >
            <Check class="h-3.5 w-3.5" />
            Apply
          </Button>
        {:else if isActiveRunning}
          <Button
            variant="outline"
            size="sm"
            class="w-[96px]"
            disabled={busy}
            onclick={() => stopGraph(activeGraphName!)}
          >
            <Square class="h-3 w-3 fill-current" />
            Unmount
          </Button>
        {:else if hasSinks}
          <Button
            size="sm"
            class="w-[96px]"
            disabled={busy}
            onclick={() =>
              activeDraft.dirty
                ? saveActive({ start: true })
                : startGraph(activeGraphName!)}
          >
            <Play class="h-3 w-3 fill-current" />
            Mount
          </Button>
        {/if}

        <!-- Right Panel / Issues Toggle (fixed icon width + corner badge, zero shift) -->
        <button
          type="button"
          onclick={() => {
            if (rightPanelOpen && rightTab === "issues") {
              rightPanelOpen = false;
            } else {
              rightPanelOpen = true;
              rightTab = "issues";
            }
          }}
          title={activeIssues.length > 0
            ? `${activeIssues.length} graph issue${activeIssues.length === 1 ? "" : "s"} (click to inspect)`
            : "Graph issues"}
          class={cn(
            "relative inline-flex h-8 w-8 items-center justify-center rounded-md transition-colors cursor-pointer",
            rightPanelOpen && rightTab === "issues"
              ? "bg-accent text-foreground"
              : activeIssues.length > 0
                ? activeHardErrors > 0
                  ? "text-destructive hover:bg-destructive/10"
                  : "text-amber-600 hover:bg-amber-500/10 dark:text-amber-400"
                : "text-muted-foreground hover:bg-accent hover:text-foreground",
          )}
        >
          <AlertCircle class="h-4 w-4" />
          {#if activeIssues.length > 0}
            <span
              class={cn(
                "absolute right-0.5 top-0.5 flex h-3.5 min-w-3.5 items-center justify-center rounded-full px-1 font-mono text-[9px] font-semibold leading-none text-white",
                activeHardErrors > 0 ? "bg-destructive" : "bg-amber-500",
              )}
            >
              {activeIssues.length > 9 ? "9+" : activeIssues.length}
            </span>
          {/if}
        </button>

        <!-- Graph menu (ComfyUI-style: Save / Revert live here + Ctrl+S) -->
        <DropdownMenu>
          {#snippet trigger({ props })}
            <Button variant="ghost" size="icon-sm" {...props} title="Graph actions">
              <MoreHorizontal class="h-4 w-4" />
            </Button>
          {/snippet}

          <Menu.Item
            disabled={!activeDraft.dirty || busy}
            onSelect={() => saveActive({ reload: false })}
            class="flex cursor-pointer items-center justify-between gap-4 rounded-sm px-2 py-1.5 text-xs outline-none data-[disabled]:cursor-not-allowed data-[disabled]:opacity-45 data-[highlighted]:bg-accent"
          >
            <span class="inline-flex items-center gap-2">
              <Save class="h-3.5 w-3.5 text-muted-foreground" />
              Save
            </span>
            <span class="font-mono text-[10px] text-muted-foreground">Ctrl+S</span>
          </Menu.Item>
          <Menu.Item
            disabled={!activeDraft.dirty || busy}
            onSelect={revertActive}
            class="flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-xs outline-none data-[disabled]:cursor-not-allowed data-[disabled]:opacity-45 data-[highlighted]:bg-accent"
          >
            <RotateCcw class="h-3.5 w-3.5 text-muted-foreground" />
            Revert unsaved changes
          </Menu.Item>
          {#if isActiveRunning}
            <Menu.Item
              disabled={busy}
              onSelect={() => activeGraphName && stopGraph(activeGraphName)}
              class="flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-xs outline-none data-[disabled]:cursor-not-allowed data-[disabled]:opacity-45 data-[highlighted]:bg-accent"
            >
              <Square class="h-3 w-3 fill-current text-muted-foreground" />
              Unmount all
            </Menu.Item>
          {/if}
          <Menu.Separator class="my-1 h-px bg-border" />
          <div class="flex items-center justify-between gap-3 px-2 py-1.5 text-xs">
            <span class="inline-flex items-center gap-1.5">
              <Zap class="h-3.5 w-3.5 text-muted-foreground" />
              Autostart on boot
            </span>
            <Switch
              checked={Boolean(activeSummary?.autostart)}
              disabled={busy}
              onCheckedChange={toggleAutostart}
            />
          </div>
          <Menu.Separator class="my-1 h-px bg-border" />
          <Menu.Item
            onSelect={() => activeGraphName && duplicateGraphByName(activeGraphName)}
            class="flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-xs outline-none data-[highlighted]:bg-accent"
          >
            <Copy class="h-3.5 w-3.5 text-muted-foreground" />
            Duplicate graph
          </Menu.Item>
          <Menu.Item
            onSelect={() => activeGraphName && exportGraphTomlByName(activeGraphName)}
            class="flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-xs outline-none data-[highlighted]:bg-accent"
          >
            <Download class="h-3.5 w-3.5 text-muted-foreground" />
            Export .toml
          </Menu.Item>
          <Menu.Separator class="my-1 h-px bg-border" />
          <Menu.Item
            onSelect={() => (deleteConfirmTarget = activeGraphName)}
            class="flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-xs text-destructive outline-none data-[highlighted]:bg-destructive/10"
          >
            <Trash2 class="h-3.5 w-3.5" />
            Delete graph
          </Menu.Item>
        </DropdownMenu>
      </div>
    {/if}
  </header>

  <!-- Main Body: Collapsible Left Panel + Canvas/TOML + Right Inspector -->
  <div class="flex min-h-0 flex-1 overflow-hidden">
    <!-- Collapsible Left Panel (Graphs | Nodes) -->
    {#if drawerOpen}
      <aside class="flex h-full w-64 shrink-0 flex-col border-r border-border bg-card">
        <!-- Drawer Switcher -->
        <div class="border-b border-border p-2">
          <div class="grid grid-cols-2 rounded-md bg-muted p-0.5">
            <button
              type="button"
              onclick={() => (drawerTab = "graphs")}
              class={cn(
                "inline-flex items-center justify-center gap-1.5 rounded py-1 text-xs font-medium transition-colors cursor-pointer",
                drawerTab === "graphs"
                  ? "bg-background text-foreground shadow-2xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <Workflow class="h-3.5 w-3.5" />
              Graphs
            </button>
            <button
              type="button"
              onclick={() => (drawerTab = "nodes")}
              class={cn(
                "inline-flex items-center justify-center gap-1.5 rounded py-1 text-xs font-medium transition-colors cursor-pointer",
                drawerTab === "nodes"
                  ? "bg-background text-foreground shadow-2xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <Blocks class="h-3.5 w-3.5" />
              Nodes
            </button>
          </div>
        </div>

        {#if drawerTab === "graphs"}
          <!-- Graphs list + Active Mounts filter -->
          <div class="space-y-2 border-b border-border px-2.5 py-2">
            <div class="flex items-center gap-1.5">
              <div class="relative flex-1">
                <Search class="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  bind:value={graphSearch}
                  placeholder="Filter graphs..."
                  class="h-7 pl-7 text-xs"
                />
              </div>
              <Button
                variant="outline"
                size="icon-sm"
                onclick={() => (newGraphOpen = true)}
                title="New Graph"
              >
                <Plus class="h-3.5 w-3.5" />
              </Button>
            </div>
            <div class="flex items-center gap-1">
              <button
                type="button"
                onclick={() => (graphFilter = "all")}
                class={cn(
                  "rounded-md px-2 py-0.5 text-[11px] font-medium transition-colors cursor-pointer",
                  graphFilter === "all"
                    ? "bg-secondary text-foreground"
                    : "text-muted-foreground hover:text-foreground",
                )}
              >
                All ({graphs.length})
              </button>
              <button
                type="button"
                onclick={() => (graphFilter = "active")}
                class={cn(
                  "inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] font-medium transition-colors cursor-pointer",
                  graphFilter === "active"
                    ? "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400"
                    : "text-muted-foreground hover:text-foreground",
                )}
              >
                <Radio class="h-3 w-3" />
                Active ({activeCount})
              </button>
            </div>
          </div>

          <div class="min-h-0 flex-1 space-y-1 overflow-y-auto p-2">
            {#each filteredGraphs as g (g.name)}
              {@const selected = activeGraphName === g.name}
              {@const running = g.status === "running" || g.status === "partial"}
              {@const runningSinks = g.sinks.filter((s) => s.status === "running")}
              <div
                class={cn(
                  "rounded-lg border transition-colors",
                  selected
                    ? "border-ring/50 bg-accent/70"
                    : "border-transparent hover:bg-accent/45",
                )}
              >
                <div
                  role="button"
                  tabindex="0"
                  onclick={() => openGraphTab(g.name)}
                  oncontextmenu={(e) => openGraphContextMenu(g, e)}
                  onkeydown={(e) => e.key === "Enter" && openGraphTab(g.name)}
                  class="flex cursor-pointer items-center justify-between gap-2 px-2.5 py-2"
                >
                  <div class="flex min-w-0 items-center gap-2">
                    <span
                      class={cn(
                        "h-2 w-2 shrink-0 rounded-full",
                        running
                          ? "bg-emerald-500"
                          : g.status === "failed"
                            ? "bg-destructive"
                            : "bg-muted-foreground/35",
                      )}
                    ></span>
                    <div class="min-w-0">
                      <div class="truncate font-mono text-xs font-medium text-foreground">
                        {g.name}
                      </div>
                      <div class="text-[10px] text-muted-foreground">
                        {g.node_count} node{g.node_count === 1 ? "" : "s"}
                        {#if g.sinks.length > 0}
                          · {runningSinks.length}/{g.sinks.length} mounted
                        {/if}
                      </div>
                    </div>
                  </div>

                  {#if g.sinks.length > 0}
                    <button
                      type="button"
                      disabled={busy}
                      onclick={(e) => {
                        e.stopPropagation();
                        running ? stopGraph(g.name) : startGraph(g.name);
                      }}
                      title={running ? "Unmount all" : "Mount"}
                      class={cn(
                        "inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md border transition-colors cursor-pointer disabled:opacity-45",
                        running
                          ? "border-border bg-background text-foreground hover:border-destructive hover:text-destructive"
                          : "border-border bg-background text-muted-foreground hover:text-foreground",
                      )}
                    >
                      {#if running}
                        <Square class="h-2.5 w-2.5 fill-current" />
                      {:else}
                        <Play class="h-2.5 w-2.5 fill-current" />
                      {/if}
                    </button>
                  {/if}
                </div>

                <!-- Live Mount Endpoints surfaced right under active graphs -->
                {#if runningSinks.length > 0}
                  <div class="space-y-1 border-t border-border/60 px-2.5 py-1.5">
                    {#each runningSinks as s (s.id)}
                      {#if s.endpoint}
                        {@const key = `${g.name}:${s.id}`}
                        <div class="flex items-center justify-between gap-1 text-[11px]">
                          <span class="truncate font-mono text-muted-foreground" title={s.endpoint}>
                            {s.endpoint}
                          </span>
                          <div class="flex shrink-0 items-center gap-0.5">
                            <button
                              type="button"
                              onclick={() => copyEndpoint(key, s.endpoint!)}
                              title="Copy address"
                              class="rounded p-1 text-muted-foreground hover:bg-background hover:text-foreground cursor-pointer"
                            >
                              {#if copiedKey === key}
                                <Check class="h-3 w-3 text-emerald-500" />
                              {:else}
                                <Copy class="h-3 w-3" />
                              {/if}
                            </button>
                            {#if s.endpoint.startsWith("http://") || s.endpoint.startsWith("https://")}
                              <a
                                href={s.endpoint}
                                target="_blank"
                                rel="noreferrer"
                                title="Open URL"
                                class="rounded p-1 text-muted-foreground hover:bg-background hover:text-foreground"
                              >
                                <ExternalLink class="h-3 w-3" />
                              </a>
                            {/if}
                          </div>
                        </div>
                      {/if}
                    {/each}
                  </div>
                {/if}
              </div>
            {/each}

            {#if filteredGraphs.length === 0}
              <div class="px-3 py-8 text-center text-xs text-muted-foreground">
                {graphs.length === 0 ? "No graphs yet" : "No matching graphs"}
              </div>
            {/if}
          </div>
        {:else}
          <!-- Nodes Palette (Sources / Operators / Mounts) -->
          <div class="border-b border-border px-2.5 py-2">
            <div class="relative">
              <Search class="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
              <Input
                bind:value={nodeSearch}
                placeholder="Search nodes & mounts..."
                class="h-7 pl-7 text-xs"
              />
            </div>
          </div>

          <div class="min-h-0 flex-1 space-y-3 overflow-y-auto p-2">
            <!-- Subgraphs Section (Reusable self-contained pipelines in this graph) -->
            {#if activeDraft?.doc}
              <div>
                <div class="mb-1 flex items-center justify-between px-1.5">
                  <span class="text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                    Subgraphs
                  </span>
                  <button
                    type="button"
                    onclick={handleCreateEmptySubgraph}
                    class="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[10px] font-medium text-violet-600 transition-colors hover:bg-violet-500/10 dark:text-violet-400 cursor-pointer"
                    title="Create a new reusable subgraph in this file"
                  >
                    <Plus class="h-3 w-3" />
                    New
                  </button>
                </div>
                {#if filteredSubgraphs.length > 0}
                  <div class="space-y-1">
                    {#each filteredSubgraphs as [sgId, def] (sgId)}
                      {@const isCurrent = activeSubgraphId === sgId}
                      <div
                        class={cn(
                          "group flex items-stretch rounded-lg border border-border/70 bg-background transition-colors",
                          isCurrent
                            ? "border-violet-500/40 bg-violet-500/5"
                            : "hover:border-violet-500/40 hover:bg-accent/50",
                        )}
                      >
                        <button
                          type="button"
                          disabled={isCurrent}
                          onpointerdown={(e) =>
                            !isCurrent &&
                            startPalettePointerDrag(e, {
                              kind: "subgraph",
                              label: sgId,
                              category: "subgraph",
                              subgraphDefId: sgId,
                            })}
                          onkeydown={(e) => {
                            if ((e.key === "Enter" || e.key === " ") && !isCurrent) {
                              e.preventDefault();
                              handleAddKind(
                                "subgraph",
                                flowCanvasRef?.viewportCenterFlow(clickAddCounter++) ?? { x: 180, y: 140 },
                                sgId,
                              );
                            }
                          }}
                          class={cn(
                            "flex min-w-0 flex-1 items-start gap-2 px-2.5 py-2 text-left select-none touch-none",
                            isCurrent ? "cursor-default opacity-75" : "cursor-grab active:cursor-grabbing",
                          )}
                        >
                          <span class="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-violet-500/12">
                            <Box class="h-3.5 w-3.5 text-violet-500" />
                          </span>
                          <div class="min-w-0 flex-1">
                            <div class="flex items-center justify-between gap-1">
                              <span class="truncate font-mono text-xs font-medium text-foreground">
                                {sgId}
                              </span>
                            </div>
                            <p class="mt-0.5 text-[10px] text-muted-foreground">
                              {Object.keys(def.nodes).length} node{Object.keys(def.nodes).length === 1 ? "" : "s"}
                              · {def.inputs.length} in
                              {#if isCurrent}
                                · editing
                              {/if}
                            </p>
                          </div>
                        </button>
                        <div class="flex shrink-0 flex-col justify-center gap-0.5 pr-1.5">
                          {#if !isCurrent}
                            <button
                              type="button"
                              onclick={() => handleEnterSubgraph(sgId)}
                              title={`Edit '${sgId}' inside`}
                              class="rounded p-1 text-muted-foreground hover:bg-muted hover:text-violet-600 dark:hover:text-violet-400 cursor-pointer"
                            >
                              <ArrowUpRight class="h-3 w-3" />
                            </button>
                          {/if}
                          <button
                            type="button"
                            onclick={() => handleDeleteSubgraphDef(sgId)}
                            title={`Delete subgraph '${sgId}'`}
                            class="rounded p-1 text-muted-foreground opacity-0 transition-opacity hover:bg-destructive/10 hover:text-destructive group-hover:opacity-100 cursor-pointer"
                          >
                            <Trash2 class="h-3 w-3" />
                          </button>
                        </div>
                      </div>
                    {/each}
                  </div>
                {:else}
                  <p class="px-1.5 text-[10px] leading-relaxed text-muted-foreground">
                    Click <span class="font-medium text-foreground">+ New</span> or multi-select nodes on the canvas to pack a reusable pipeline.
                  </p>
                {/if}
              </div>
            {/if}

            {#each ["source", "operator", "sink"] as const as cat}
              {@const items = filteredPalette.filter((m) => m.category === cat)}
              {#if items.length > 0}
                <div>
                  <div class="mb-1 px-1.5 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                    {cat === "source" ? "Sources" : cat === "operator" ? "Operators" : "Mounts (Sinks)"}
                  </div>
                  <div class="space-y-1">
                    {#each items as item (item.kind)}
                      {@const avail = isKindAvailable(
                        item,
                        health?.platform,
                        health?.node_kinds ?? [],
                        health?.sink_kinds ?? [],
                      )}
                      <button
                        type="button"
                        disabled={!avail.available || !activeDraft?.doc}
                        onpointerdown={(e) =>
                          avail.available &&
                          activeDraft?.doc &&
                          startPalettePointerDrag(e, {
                            kind: item.kind,
                            label: item.label,
                            category: item.category,
                          })}
                        onkeydown={(e) => {
                          if ((e.key === "Enter" || e.key === " ") && avail.available && activeDraft?.doc) {
                            e.preventDefault();
                            handleAddKind(
                              item.kind,
                              flowCanvasRef?.viewportCenterFlow(clickAddCounter++) ?? { x: 180, y: 140 },
                            );
                          }
                        }}
                        class={cn(
                          "group flex w-full flex-col rounded-lg border border-border/70 bg-background px-2.5 py-2 text-left transition-colors select-none touch-none",
                          avail.available && activeDraft?.doc
                            ? "cursor-grab hover:border-foreground/30 hover:bg-accent/50 active:cursor-grabbing"
                            : "cursor-not-allowed opacity-45",
                        )}
                      >
                        <div class="flex items-start gap-2">
                          <span class="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-muted">
                            <NodeKindIcon kind={item.kind} colored class="h-3.5 w-3.5" />
                          </span>
                          <div class="min-w-0 flex-1">
                            <div class="flex items-center justify-between gap-1.5">
                              <span class="truncate text-xs font-medium text-foreground">{item.label}</span>
                              {#if !avail.available && avail.reason}
                                <span class="shrink-0 text-[10px] text-muted-foreground">{avail.reason}</span>
                              {:else}
                                <span class="shrink-0 font-mono text-[10px] text-muted-foreground">{item.kind}</span>
                              {/if}
                            </div>
                            <p class="mt-0.5 line-clamp-2 text-[10px] leading-snug text-muted-foreground">
                              {item.description}
                            </p>
                          </div>
                        </div>
                      </button>
                    {/each}
                  </div>
                </div>
              {/if}
            {/each}
          </div>
        {/if}
      </aside>
    {/if}

    <!-- Center Surface: Welcome Empty State OR Canvas / TOML -->
    <main class="relative flex min-w-0 flex-1 flex-col overflow-hidden bg-background">
      {#if activeDraft?.diskChanged}
        <div class="flex items-center justify-between gap-3 border-b border-amber-500/30 bg-amber-500/10 px-4 py-2 text-xs text-amber-800 dark:text-amber-300">
          <div class="flex items-center gap-2">
            <AlertTriangle class="h-3.5 w-3.5 shrink-0" />
            <span>This graph was modified on disk while you have unsaved edits.</span>
          </div>
          <div class="flex items-center gap-1.5">
            <Button
              variant="ghost"
              size="xs"
              onclick={() => {
                if (activeGraphName) {
                  drafts[activeGraphName] = { ...activeDraft, diskChanged: false };
                }
              }}
            >
              Keep draft
            </Button>
            <Button
              variant="outline"
              size="xs"
              onclick={() => activeGraphName && loadGraphFromServer(activeGraphName)}
            >
              Reload from disk
            </Button>
          </div>
        </div>
      {/if}

      {#if graphs.length === 0 && !activeDraft}
        <!-- Clean First-Run Empty State -->
        <div class="flex h-full flex-col items-center justify-center p-8">
          <div class="w-full max-w-xl space-y-5 text-center">
            <div class="space-y-1.5">
              <h2 class="text-lg font-semibold tracking-tight text-foreground">
                Create your first VFS Graph
              </h2>
              <p class="text-xs text-muted-foreground">
                Compose local folders, archive unpackers, overlays, and caches — then mount them or browse any node directly.
              </p>
            </div>
            <div class="grid grid-cols-2 gap-3 text-left">
              {#each GRAPH_TEMPLATES as tpl (tpl.id)}
                <button
                  type="button"
                  onclick={() => createGraph(tpl.id === "blank" ? "workspace" : tpl.id, tpl.toml)}
                  class="flex flex-col rounded-xl border border-border bg-card p-4 transition-colors hover:border-ring/60 hover:bg-accent/50 cursor-pointer"
                >
                  <div class="flex items-center gap-2 text-xs font-semibold text-foreground">
                    {#if tpl.id === "basic"}
                      <Folder class="h-4 w-4 text-emerald-500" />
                    {:else if tpl.id === "archive"}
                      <Package class="h-4 w-4 text-indigo-500" />
                    {:else if tpl.id === "overlay"}
                      <Layers class="h-4 w-4 text-amber-500" />
                    {:else}
                      <Sparkles class="h-4 w-4 text-muted-foreground" />
                    {/if}
                    {tpl.label}
                  </div>
                  <p class="mt-1.5 text-[11px] leading-relaxed text-muted-foreground">
                    {tpl.description}
                  </p>
                </button>
              {/each}
            </div>
            <div>
              <Button variant="outline" size="sm" onclick={() => (newGraphOpen = true)}>
                <Plus class="h-3.5 w-3.5" />
                Custom name or import .toml
              </Button>
            </div>
          </div>
        </div>
      {:else if !activeDraft}
        <div class="flex h-full items-center justify-center text-xs text-muted-foreground">
          Select a graph on the left or create a new one.
        </div>
      {:else if activeDraft.mode === "toml"}
        <div class="min-h-0 flex-1">
          <TomlEditor
            value={activeDraft.toml}
            {dark}
            onchange={handleTomlEdit}
            onsave={() =>
              saveActive({ reload: isActiveRunning && activeDraft.valid })}
          />
        </div>
      {:else if activeDraft.doc && activeGraphName}
        <div class="min-h-0 flex-1">
          <FlowCanvas
            bind:this={flowCanvasRef}
            active={active && activeDraft.mode === "canvas"}
            graphName={activeGraphName}
            doc={activeDraft.doc}
            subgraphStack={activeSubgraphStack}
            sinksRuntime={activeSummary?.sinks ?? []}
            exclusiveNodes={activeDraft.exclusiveNodes}
            {nodeWritableMap}
            {highlightedIssueIds}
            selectedId={activeDraft.selectedFlowId}
            {dark}
            {busy}
            canUndo={activeDraft.undoStack.length > 0}
            canRedo={activeDraft.redoStack.length > 0}
            platform={health?.platform}
            nodeKinds={health?.node_kinds ?? []}
            sinkKinds={health?.sink_kinds ?? []}
            draggingKind={paletteDrag?.kind ?? null}
            onSelect={(fid) => {
              if (activeGraphName) {
                drafts[activeGraphName] = { ...activeDraft, selectedFlowId: fid };
              }
              if (fid && !fid.startsWith("sg:")) {
                rightPanelOpen = true;
                rightTab = "properties";
              } else if (rightTab === "properties") {
                rightPanelOpen = false;
              }
            }}
            onConnect={handleConnectEdge}
            onDeleteItems={handleDeleteItems}
            onDuplicateItems={handleDuplicateItems}
            onLayoutChange={handleLayoutChange}
            onAddKind={handleAddKind}
            onStartSink={(sid) => activeGraphName && startGraph(activeGraphName, [sid])}
            onStopSink={(sid) => activeGraphName && stopGraph(activeGraphName, sid)}
            onEnterSubgraph={handleEnterSubgraph}
            onNavigateBreadcrumb={handleNavigateBreadcrumb}
            onPackSelected={handlePackSelected}
            onUnpackSubgraph={handleUnpackSubgraph}
            onCreateSubgraph={handleCreateEmptySubgraph}
            onSetSubgraphOutput={handleSetSubgraphOutput}
            onAddSubgraphPort={handleAddSubgraphPort}
            onRemoveSubgraphPort={handleRemoveSubgraphPort}
            onOpenInCommander={(nid, upstreamId) =>
              activeGraphName && onOpenInCommander(activeGraphName, nid, upstreamId)}
            onCopyEndpoint={(ep) => copyEndpoint(ep, ep)}
            onUndo={() => applyHistoryStep("undo")}
            onRedo={() => applyHistoryStep("redo")}
          />
        </div>
      {/if}
    </main>

    <!-- Right Side Panel (ComfyUI-style Properties | Issues tabs; zero canvas layout jump) -->
    {#if activeGraphName && activeDraft && rightPanelOpen}
      <aside class="flex h-full w-76 shrink-0 flex-col border-l border-border bg-card">
        <div class="flex items-center justify-between gap-2 border-b border-border px-2 py-1.5">
          <div class="grid flex-1 grid-cols-2 rounded-md bg-muted p-0.5">
            <button
              type="button"
              onclick={() => (rightTab = "properties")}
              class={cn(
                "inline-flex items-center justify-center gap-1.5 rounded py-1 text-xs font-medium transition-colors cursor-pointer",
                rightTab === "properties"
                  ? "bg-background text-foreground shadow-2xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <SlidersHorizontal class="h-3 w-3" />
              Properties
            </button>
            <button
              type="button"
              onclick={() => (rightTab = "issues")}
              class={cn(
                "inline-flex items-center justify-center gap-1.5 rounded py-1 text-xs font-medium transition-colors cursor-pointer",
                rightTab === "issues"
                  ? "bg-background text-foreground shadow-2xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <AlertCircle
                class={cn(
                  "h-3 w-3",
                  activeHardErrors > 0
                    ? "text-destructive"
                    : activeIssues.length > 0
                      ? "text-amber-500"
                      : "",
                )}
              />
              Issues
              {#if activeIssues.length > 0}
                <span
                  class={cn(
                    "rounded-full px-1.5 py-0.2 font-mono text-[10px] leading-tight",
                    activeHardErrors > 0
                      ? "bg-destructive/15 text-destructive"
                      : "bg-amber-500/15 text-amber-700 dark:text-amber-400",
                  )}
                >
                  {activeIssues.length}
                </span>
              {/if}
            </button>
          </div>
          <Button
            variant="ghost"
            size="icon-xs"
            onclick={() => {
              rightPanelOpen = false;
              hoveredIssueFlowId = null;
            }}
            title="Close panel"
          >
            <X class="h-3.5 w-3.5" />
          </Button>
        </div>

        {#if rightTab === "properties"}
          {#if hasInspectableSelection && activeDraft.doc && activeDraft.selectedFlowId}
            <InspectorPanel
              active={active}
              {dark}
              graphName={activeGraphName}
              doc={activeDraft.doc}
              subgraphId={activeSubgraphId}
              selectedFlowId={activeDraft.selectedFlowId}
              nodeSummary={selectedNodeSummary}
              sinksRuntime={activeSummary?.sinks ?? []}
              exclusiveNodes={activeDraft.exclusiveNodes}
              {busy}
              onChangeDoc={handleDocMutation}
              onSelectId={(fid) => {
                if (activeGraphName) {
                  drafts[activeGraphName] = { ...activeDraft, selectedFlowId: fid };
                }
                if (!fid) {
                  rightPanelOpen = false;
                }
              }}
              onDelete={(fid) => handleDeleteItems([fid], [])}
              onStartSink={(sid) => activeGraphName && startGraph(activeGraphName, [sid])}
              onStopSink={(sid) => activeGraphName && stopGraph(activeGraphName, sid)}
              onOpenInCommander={(nid, upstreamId) =>
                activeGraphName && onOpenInCommander(activeGraphName, nid, upstreamId)}
              onEnterSubgraph={handleEnterSubgraph}
              onUnpackSubgraph={handleUnpackSubgraph}
            />
          {:else}
            <div class="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center text-xs text-muted-foreground">
              <SlidersHorizontal class="h-5 w-5 opacity-40" />
              <span>Select a node or mount on the canvas to inspect its properties.</span>
            </div>
          {/if}
        {:else}
          <!-- Issues Tab -->
          <div class="min-h-0 flex-1 space-y-1.5 overflow-y-auto p-2.5">
            {#if activeIssues.length === 0}
              <div class="flex h-full flex-col items-center justify-center gap-2 py-12 text-center text-xs text-muted-foreground">
                <CheckCircle2 class="h-6 w-6 text-emerald-500/80" />
                <div class="font-medium text-foreground">No issues detected</div>
                <p class="max-w-[200px] text-[11px] text-muted-foreground">
                  This graph is valid and ready to mount.
                </p>
              </div>
            {:else}
              {#each activeIssues as issue (issue.id)}
                <button
                  type="button"
                  onmouseenter={() => (hoveredIssueFlowId = issue.flowId ?? null)}
                  onmouseleave={() => (hoveredIssueFlowId = null)}
                  onclick={() => focusIssue(issue)}
                  class={cn(
                    "group flex w-full flex-col gap-1 rounded-lg border px-2.5 py-2 text-left transition-colors cursor-pointer",
                    issue.severity === "error"
                      ? "border-destructive/30 bg-destructive/5 hover:border-destructive/55 hover:bg-destructive/10"
                      : "border-amber-500/30 bg-amber-500/5 hover:border-amber-500/55 hover:bg-amber-500/10",
                  )}
                >
                  <div class="flex items-center justify-between gap-2">
                    <div class="flex min-w-0 items-center gap-1.5">
                      {#if issue.kind}
                        <NodeKindIcon kind={issue.kind} colored class="h-3.5 w-3.5 shrink-0" />
                      {:else if issue.scope === "toml"}
                        <Code2 class="h-3.5 w-3.5 shrink-0 text-destructive" />
                      {:else}
                        <AlertCircle
                          class={cn(
                            "h-3.5 w-3.5 shrink-0",
                            issue.severity === "error" ? "text-destructive" : "text-amber-500",
                          )}
                        />
                      {/if}
                      <span class="truncate font-mono text-xs font-semibold text-foreground">
                        {issue.targetId ?? "Graph"}
                      </span>
                      {#if issue.subgraphId}
                        <span class="truncate rounded bg-violet-500/12 px-1 py-0.5 font-mono text-[9.5px] text-violet-700 dark:text-violet-300">
                          {issue.subgraphId}
                        </span>
                      {/if}
                    </div>
                    <span
                      class={cn(
                        "h-1.5 w-1.5 shrink-0 rounded-full",
                        issue.severity === "error" ? "bg-destructive" : "bg-amber-500",
                      )}
                    ></span>
                  </div>
                  <p class="text-[11px] leading-snug text-muted-foreground break-words">
                    {issue.message}
                  </p>
                </button>
              {/each}
            {/if}
          </div>
        {/if}
      </aside>
    {/if}
  </div>
</div>

<NewGraphDialog
  bind:open={newGraphOpen}
  existingNames={graphs.map((g) => g.name)}
  onCreate={createGraph}
/>

<AlertDialog
  open={deleteConfirmTarget !== null}
  onOpenChange={(o) => {
    if (!o) deleteConfirmTarget = null;
  }}
  title={`Delete '${deleteConfirmTarget ?? ""}'?`}
  description="This stops any active mounts for this graph and permanently deletes its .toml file."
  confirmLabel="Delete"
  destructive
  {busy}
  onConfirm={confirmDeleteGraph}
/>

<AlertDialog
  open={discardTabTarget !== null}
  onOpenChange={(o) => {
    if (!o) discardTabTarget = null;
  }}
  title={`Discard unsaved changes to '${discardTabTarget ?? ""}'?`}
  description="Closing this tab will discard your unsaved edits. Save first if you want to keep them."
  confirmLabel="Discard & Close"
  destructive
  onConfirm={() => {
    if (discardTabTarget) {
      const target = discardTabTarget;
      discardTabTarget = null;
      closeTab(target, undefined, true);
    }
  }}
/>

<ContextMenu
  open={graphCtxMenu.open}
  x={graphCtxMenu.x}
  y={graphCtxMenu.y}
  items={graphCtxMenu.items}
  onClose={() => (graphCtxMenu = { ...graphCtxMenu, open: false })}
/>

{#if paletteDrag}
  <div
    class={cn(
      "pointer-events-none fixed z-50 w-52 -translate-x-1/2 -translate-y-1/2 rounded-xl border bg-card/95 text-card-foreground shadow-2xl backdrop-blur-xs transition-transform",
      paletteDrag.overCanvas ? "scale-100 ring-2 ring-ring" : "scale-95 opacity-80 border-border",
    )}
    style={`left: ${paletteDrag.x}px; top: ${paletteDrag.y}px;`}
  >
    <div
      class={cn(
        "flex items-center justify-between gap-2 rounded-t-[11px] border-b border-border/70 px-3 py-1.5",
        paletteDrag.category === "source"
          ? "bg-emerald-500/12 text-emerald-800 dark:text-emerald-300"
          : paletteDrag.category === "sink"
            ? "bg-amber-500/12 text-amber-800 dark:text-amber-300"
            : paletteDrag.category === "subgraph"
              ? "bg-violet-500/12 text-violet-800 dark:text-violet-300"
              : "bg-indigo-500/12 text-indigo-800 dark:text-indigo-300",
      )}
    >
      <div class="flex min-w-0 items-center gap-1.5">
        <NodeKindIcon kind={paletteDrag.kind} class="h-3.5 w-3.5" />
        <span class="truncate text-xs font-semibold text-foreground">{paletteDrag.label}</span>
      </div>
      <span class="font-mono text-[10px] opacity-75">
        {paletteDrag.subgraphDefId ? "subgraph" : paletteDrag.kind}
      </span>
    </div>
    <div class="px-3 py-1.5 text-[10px] text-muted-foreground">
      {paletteDrag.overCanvas ? "Drop to add to canvas" : "Drag onto canvas"}
    </div>
  </div>
{/if}
