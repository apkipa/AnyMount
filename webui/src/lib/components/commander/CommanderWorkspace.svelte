<script lang="ts">
  import { toast } from "svelte-sonner";
  import {
    ArrowLeftRight,
    CheckSquare,
    Columns2,
    Copy,
    Download,
    Eye,
    FolderOpen,
    FolderPlus,
    GitCompareArrows,
    Link2,
    Pencil,
    RefreshCw,
    Trash2,
    Upload,
  } from "@lucide/svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import Dialog from "$lib/components/ui/Dialog.svelte";
  import AlertDialog from "$lib/components/ui/AlertDialog.svelte";
  import ContextMenu, { type ContextMenuItem } from "$lib/components/ui/ContextMenu.svelte";
  import CommanderPane, { type DiffStatus } from "./CommanderPane.svelte";
  import FilePreviewDialog from "./FilePreviewDialog.svelte";
  import { api, type GraphSummary, type LsEntry } from "$lib/api";
  import { cn, copyToClipboard, formatBytes } from "$lib/utils";

  interface PaneState {
    graph: string;
    node: string;
    path: string;
    writable: boolean;
    exclusiveOwner: string | null;
    entries: LsEntry[];
    loading: boolean;
    error: string | null;
    selectedNames: Set<string>;
    cursorName: string | null;
  }

  interface Props {
    active: boolean;
    graphs: GraphSummary[];
    initialLeft?: { graph: string; node: string } | null;
    initialRight?: { graph: string; node: string } | null;
  }

  let { active, graphs, initialLeft = null, initialRight = null }: Props = $props();

  function emptyPane(): PaneState {
    return {
      graph: "",
      node: "",
      path: "/",
      writable: false,
      exclusiveOwner: null,
      entries: [],
      loading: false,
      error: null,
      selectedNames: new Set(),
      cursorName: null,
    };
  }

  let left = $state<PaneState>(emptyPane());
  let right = $state<PaneState>(emptyPane());
  let activeSide = $state<"left" | "right">("left");
  let compareEnabled = $state(false);
  let busy = $state(false);

  let leftPickerOpen = $state(false);
  let rightPickerOpen = $state(false);
  let leftFilterEl: HTMLInputElement | null = $state(null);
  let rightFilterEl: HTMLInputElement | null = $state(null);
  let leftPaneRef = $state<{ getVisibleEntries: () => LsEntry[]; startPathEdit: () => void } | null>(null);
  let rightPaneRef = $state<{ getVisibleEntries: () => LsEntry[]; startPathEdit: () => void } | null>(null);
  let uploadInput: HTMLInputElement | null = $state(null);
  let ctxMenu = $state<{ open: boolean; x: number; y: number; items: ContextMenuItem[] }>({
    open: false,
    x: 0,
    y: 0,
    items: [],
  });

  // Dialog states
  let previewTarget = $state<{
    open: boolean;
    graph: string;
    node: string;
    path: string;
    filename: string;
    size: number | null;
  }>({ open: false, graph: "", node: "", path: "", filename: "", size: null });

  let mkdirOpen = $state(false);
  let mkdirName = $state("");

  let renameOpen = $state(false);
  let renameFrom = $state("");
  let renameTo = $state("");

  let deleteOpen = $state(false);
  let deleteTargets = $state<string[]>([]);

  const activePane = $derived(activeSide === "left" ? left : right);
  const otherPane = $derived(activeSide === "left" ? right : left);

  function pickDefaultVfs(skipGraph?: string, skipNode?: string): { graph: string; node: string } | null {
    for (const g of graphs) {
      for (const n of g.nodes) {
        if (g.name === skipGraph && n.id === skipNode) continue;
        return { graph: g.name, node: n.id };
      }
    }
    const firstG = graphs.find((g) => g.nodes.length > 0);
    return firstG ? { graph: firstG.name, node: firstG.nodes[0].id } : null;
  }

  /** External jump from Canvas Inspector ("Open VFS in Commander"). */
  export function focusTarget(
    graphName: string,
    nodeId: string,
    upstreamNodeId: string | null,
  ) {
    activeSide = "left";
    loadPane("left", graphName, nodeId, "/");
    if (upstreamNodeId) {
      loadPane("right", graphName, upstreamNodeId, "/");
      compareEnabled = true;
    } else if (!right.graph) {
      const alt = pickDefaultVfs(graphName, nodeId) ?? { graph: graphName, node: nodeId };
      loadPane("right", alt.graph, alt.node, "/");
    }
  }

  // Initialize defaults once graphs are available
  let initialized = false;
  $effect(() => {
    if (initialized || graphs.length === 0) return;
    initialized = true;
    const l = initialLeft ?? pickDefaultVfs();
    if (l) {
      loadPane("left", l.graph, l.node, "/");
      const r = initialRight ?? pickDefaultVfs(l.graph, l.node) ?? l;
      loadPane("right", r.graph, r.node, "/");
    }
  });

  function joinPath(dir: string, name: string): string {
    return dir === "/" ? `/${name}` : `${dir.replace(/\/$/, "")}/${name}`;
  }

  async function loadPane(
    side: "left" | "right",
    graph: string,
    node: string,
    path: string,
  ) {
    const cur = side === "left" ? left : right;
    const updated: PaneState = {
      ...cur,
      graph,
      node,
      path,
      loading: true,
      error: null,
      selectedNames: new Set(),
    };
    if (side === "left") left = updated;
    else right = updated;

    try {
      const res = await api.listDir(graph, node, path);
      const next: PaneState = {
        graph: res.graph,
        node: res.node,
        path: res.path,
        writable: res.writable,
        exclusiveOwner: res.exclusive_owner,
        entries: res.entries,
        loading: false,
        error: null,
        selectedNames: new Set(),
        cursorName: res.entries[0]?.name ?? null,
      };
      if (side === "left") left = next;
      else right = next;
    } catch (err) {
      const next: PaneState = {
        ...(side === "left" ? left : right),
        loading: false,
        error: err instanceof Error ? err.message : String(err),
        entries: [],
      };
      if (side === "left") left = next;
      else right = next;
    }
  }

  function refreshSide(side: "left" | "right") {
    const p = side === "left" ? left : right;
    if (p.graph && p.node) {
      loadPane(side, p.graph, p.node, p.path);
    }
  }

  function getSelectedEntries(p: PaneState): LsEntry[] {
    if (p.selectedNames.size > 0) {
      return p.entries.filter((e) => p.selectedNames.has(e.name));
    }
    if (p.cursorName) {
      const cur = p.entries.find((e) => e.name === p.cursorName);
      if (cur) return [cur];
    }
    return [];
  }

  function getVisibleEntriesForSide(side: "left" | "right"): LsEntry[] {
    const ref = side === "left" ? leftPaneRef : rightPaneRef;
    const p = side === "left" ? left : right;
    return ref?.getVisibleEntries() ?? p.entries;
  }

  function handleToggleSelect(
    side: "left" | "right",
    name: string,
    opts?: { range?: boolean; single?: boolean },
  ) {
    const p = side === "left" ? left : right;
    const nextSel = new Set(opts?.single ? [] : p.selectedNames);
    if (opts?.range && p.cursorName) {
      const names = getVisibleEntriesForSide(side).map((e) => e.name);
      const a = names.indexOf(p.cursorName);
      const b = names.indexOf(name);
      if (a !== -1 && b !== -1) {
        const [lo, hi] = a < b ? [a, b] : [b, a];
        for (let i = lo; i <= hi; i++) nextSel.add(names[i]);
      }
    } else if (opts?.single) {
      nextSel.add(name);
    } else {
      if (nextSel.has(name)) nextSel.delete(name);
      else nextSel.add(name);
    }
    if (side === "left") left = { ...left, selectedNames: nextSel };
    else right = { ...right, selectedNames: nextSel };
  }

  function selectAllInSide(side: "left" | "right") {
    const visible = getVisibleEntriesForSide(side);
    const nextSel = new Set(visible.map((e) => e.name));
    if (side === "left") left = { ...left, selectedNames: nextSel };
    else right = { ...right, selectedNames: nextSel };
  }

  function clearSelectionInSide(side: "left" | "right") {
    if (side === "left") left = { ...left, selectedNames: new Set() };
    else right = { ...right, selectedNames: new Set() };
  }

  function openEntryContextMenu(side: "left" | "right", entry: LsEntry, e: MouseEvent) {
    activeSide = side;
    const pane = side === "left" ? left : right;
    const targetPane = side === "left" ? right : left;
    // Standard file manager behavior: if right-clicked item isn't selected, select it exclusively.
    if (!pane.selectedNames.has(entry.name)) {
      const next = { ...pane, cursorName: entry.name, selectedNames: new Set([entry.name]) };
      if (side === "left") left = next;
      else right = next;
    } else if (pane.cursorName !== entry.name) {
      if (side === "left") left = { ...left, cursorName: entry.name };
      else right = { ...right, cursorName: entry.name };
    }

    const updatedPane = side === "left" ? left : right;
    const batch = getSelectedEntries(updatedPane);
    const single = batch.length === 1;
    const fullPath = joinPath(updatedPane.path, entry.name);
    const items: ContextMenuItem[] = [
      {
        type: "label",
        label: single ? entry.name : `${batch.length} items selected`,
      },
    ];

    if (single) {
      items.push(
        entry.is_dir
          ? {
              id: "cmd-open",
              label: "Open folder",
              shortcut: "Enter",
              icon: FolderOpen,
              onSelect: () => handleOpenEntry(side, entry),
            }
          : {
              id: "cmd-view",
              label: "Preview",
              shortcut: "F3",
              icon: Eye,
              onSelect: () => handleOpenEntry(side, entry),
            },
      );
      if (!entry.is_dir) {
        items.push({
          id: "cmd-download",
          label: "Download",
          icon: Download,
          onSelect: () => downloadActiveFile(),
        });
      }
    }

    items.push(
      {
        id: "cmd-copy",
        label: side === "left" ? "Copy to Right pane" : "Copy to Left pane",
        shortcut: "F5",
        icon: Copy,
        disabled: busy || !targetPane.writable,
        onSelect: () => copySelectedToOther(),
      },
      {
        id: "cmd-copy-path",
        label: "Copy VFS path",
        icon: Link2,
        onSelect: async () => {
          if (await copyToClipboard(fullPath)) {
            toast.success(`Copied ${fullPath}`);
          }
        },
      },
      { type: "separator" },
      {
        id: "cmd-rename",
        label: "Rename",
        shortcut: "F2",
        icon: Pencil,
        disabled: busy || !updatedPane.writable || !single,
        onSelect: () => openRename(),
      },
      {
        id: "cmd-delete",
        label: single ? "Delete" : `Delete (${batch.length})`,
        shortcut: "Del",
        icon: Trash2,
        destructive: true,
        disabled: busy || !updatedPane.writable,
        onSelect: () => openDelete(),
      },
    );

    ctxMenu = { open: true, x: e.clientX, y: e.clientY, items };
  }

  function openPaneContextMenu(side: "left" | "right", e: MouseEvent) {
    activeSide = side;
    const pane = side === "left" ? left : right;
    const items: ContextMenuItem[] = [
      { type: "label", label: `${pane.graph || "VFS"} · ${pane.path}` },
      {
        id: "pane-mkdir",
        label: "New Folder",
        shortcut: "F7",
        icon: FolderPlus,
        disabled: busy || !pane.writable,
        onSelect: () => {
          mkdirName = "";
          mkdirOpen = true;
        },
      },
      {
        id: "pane-upload",
        label: "Upload Files...",
        icon: Upload,
        disabled: busy || !pane.writable,
        onSelect: () => uploadInput?.click(),
      },
      { type: "separator" },
      {
        id: "pane-select-all",
        label: "Select All",
        shortcut: "Ctrl+A",
        icon: CheckSquare,
        disabled: getVisibleEntriesForSide(side).length === 0,
        onSelect: () => selectAllInSide(side),
      },
      {
        id: "pane-refresh",
        label: "Refresh",
        shortcut: "Ctrl+R",
        icon: RefreshCw,
        disabled: !pane.graph || !pane.node,
        onSelect: () => refreshSide(side),
      },
      {
        id: "pane-compare",
        label: compareEnabled ? "Disable Compare" : "Compare Panes",
        shortcut: "Shift+F2",
        icon: GitCompareArrows,
        onSelect: () => (compareEnabled = !compareEnabled),
      },
    ];
    ctxMenu = { open: true, x: e.clientX, y: e.clientY, items };
  }

  function handleOpenEntry(side: "left" | "right", entry: LsEntry) {
    const p = side === "left" ? left : right;
    const full = joinPath(p.path, entry.name);
    if (entry.is_dir) {
      loadPane(side, p.graph, p.node, full);
    } else {
      previewTarget = {
        open: true,
        graph: p.graph,
        node: p.node,
        path: full,
        filename: entry.name,
        size: entry.size,
      };
    }
  }

  function viewActiveFile() {
    const chosen = getSelectedEntries(activePane).find((e) => !e.is_dir);
    if (!chosen) return;
    handleOpenEntry(activeSide, chosen);
  }

  function downloadActiveFile() {
    const chosen = getSelectedEntries(activePane).find((e) => !e.is_dir);
    if (!chosen) return;
    const a = document.createElement("a");
    a.href = api.downloadUrl(activePane.graph, activePane.node, joinPath(activePane.path, chosen.name));
    a.download = chosen.name;
    a.click();
  }

  async function copySelectedToOther() {
    const items = getSelectedEntries(activePane);
    if (items.length === 0) {
      toast.info("Select one or more items first");
      return;
    }
    if (!otherPane.writable) {
      toast.error("Destination VFS is read-only");
      return;
    }
    busy = true;
    try {
      const res = await api.copyVfs({
        src_graph: activePane.graph,
        src_node: activePane.node,
        src_paths: items.map((e) => joinPath(activePane.path, e.name)),
        dst_graph: otherPane.graph,
        dst_node: otherPane.node,
        dst_dir: otherPane.path,
        overwrite: true,
      });
      toast.success(
        `Copied ${res.files_copied} file(s), ${res.dirs_created} folder(s) (${formatBytes(res.bytes_copied)})`,
      );
      refreshSide(activeSide === "left" ? "right" : "left");
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  async function submitMkdir() {
    const name = mkdirName.trim();
    if (!name || name.includes("/") || name.includes("\\")) {
      toast.error("Invalid folder name");
      return;
    }
    busy = true;
    try {
      await api.mkdir(activePane.graph, activePane.node, joinPath(activePane.path, name));
      mkdirOpen = false;
      mkdirName = "";
      refreshSide(activeSide);
      toast.success(`Created folder '${name}'`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  function openRename() {
    const items = getSelectedEntries(activePane);
    if (items.length !== 1 || !activePane.writable) return;
    renameFrom = items[0].name;
    renameTo = items[0].name;
    renameOpen = true;
  }

  async function submitRename() {
    const nextName = renameTo.trim();
    if (!nextName || nextName === renameFrom || nextName.includes("/") || nextName.includes("\\")) {
      return;
    }
    busy = true;
    try {
      await api.rename(
        activePane.graph,
        activePane.node,
        joinPath(activePane.path, renameFrom),
        joinPath(activePane.path, nextName),
        false,
      );
      renameOpen = false;
      refreshSide(activeSide);
      toast.success(`Renamed to '${nextName}'`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  function openDelete() {
    const items = getSelectedEntries(activePane);
    if (items.length === 0 || !activePane.writable) return;
    deleteTargets = items.map((e) => e.name);
    deleteOpen = true;
  }

  async function confirmDelete() {
    busy = true;
    try {
      for (const name of deleteTargets) {
        await api.remove(activePane.graph, activePane.node, joinPath(activePane.path, name), true);
      }
      refreshSide(activeSide);
      toast.success(`Deleted ${deleteTargets.length} item(s)`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
      deleteTargets = [];
    }
  }

  async function handleUploadFiles(e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    const files = Array.from(input.files ?? []);
    if (files.length === 0 || !activePane.writable) return;
    busy = true;
    try {
      for (const file of files) {
        await api.uploadFile(
          activePane.graph,
          activePane.node,
          joinPath(activePane.path, file.name),
          file,
        );
      }
      refreshSide(activeSide);
      toast.success(`Uploaded ${files.length} file(s)`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
      input.value = "";
    }
  }

  function swapPanes() {
    const prevLeft = left;
    left = right;
    right = prevLeft;
  }

  // Side-by-side directory compare maps (Shift+F2)
  const compareMaps = $derived.by(() => {
    if (!compareEnabled) return { left: null, right: null };
    const rMap = new Map(right.entries.map((e) => [e.name, e]));
    const lMap = new Map(left.entries.map((e) => [e.name, e]));
    const leftDiff = new Map<string, DiffStatus>();
    const rightDiff = new Map<string, DiffStatus>();

    for (const e of left.entries) {
      const other = rMap.get(e.name);
      if (!other || other.is_dir !== e.is_dir) leftDiff.set(e.name, "only");
      else if (!e.is_dir && e.size !== other.size) leftDiff.set(e.name, "diff");
      else leftDiff.set(e.name, "same");
    }
    for (const e of right.entries) {
      const other = lMap.get(e.name);
      if (!other || other.is_dir !== e.is_dir) rightDiff.set(e.name, "only");
      else if (!e.is_dir && e.size !== other.size) rightDiff.set(e.name, "diff");
      else rightDiff.set(e.name, "same");
    }
    return { left: leftDiff, right: rightDiff };
  });

  function handleKeyDown(e: KeyboardEvent) {
    if (!active || ctxMenu.open) return;
    if (previewTarget.open || mkdirOpen || renameOpen || deleteOpen) return;
    if (document.querySelector('[role="dialog"], [role="alertdialog"]')) return;

    const el = e.target as HTMLElement | null;
    const tag = el?.tagName;
    const isInput = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || Boolean(el?.isContentEditable);

    if (e.altKey && e.key === "F1") {
      e.preventDefault();
      activeSide = "left";
      leftPickerOpen = true;
      return;
    }
    if (e.altKey && e.key === "F2") {
      e.preventDefault();
      activeSide = "right";
      rightPickerOpen = true;
      return;
    }
    if (isInput) return;

    const mod = e.ctrlKey || e.metaKey;
    const visible = getVisibleEntriesForSide(activeSide);

    if (mod && e.key.toLowerCase() === "l") {
      e.preventDefault();
      (activeSide === "left" ? leftPaneRef : rightPaneRef)?.startPathEdit();
      return;
    }
    if (mod && e.key.toLowerCase() === "a") {
      e.preventDefault();
      selectAllInSide(activeSide);
      return;
    }
    if (mod && e.key.toLowerCase() === "r") {
      e.preventDefault();
      refreshSide(activeSide);
      return;
    }
    if (e.key === "Escape") {
      if (activePane.selectedNames.size > 0) {
        e.preventDefault();
        clearSelectionInSide(activeSide);
      }
      return;
    }

    if (e.key === "Tab") {
      e.preventDefault();
      activeSide = activeSide === "left" ? "right" : "left";
    } else if (e.key === "/") {
      e.preventDefault();
      (activeSide === "left" ? leftFilterEl : rightFilterEl)?.focus();
    } else if (e.key === "Backspace") {
      const segs = activePane.path.split("/").filter(Boolean);
      if (segs.length > 0) {
        e.preventDefault();
        segs.pop();
        loadPane(activeSide, activePane.graph, activePane.node, segs.length === 0 ? "/" : `/${segs.join("/")}`);
      }
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp" || e.key === "Home" || e.key === "End") {
      if (visible.length === 0) return;
      e.preventDefault();
      const idx = activePane.cursorName ? visible.findIndex((x) => x.name === activePane.cursorName) : -1;
      let nextIdx = 0;
      if (e.key === "ArrowDown") {
        nextIdx = Math.min(visible.length - 1, idx + 1);
      } else if (e.key === "ArrowUp") {
        nextIdx = Math.max(0, idx <= 0 ? 0 : idx - 1);
      } else if (e.key === "Home") {
        nextIdx = 0;
      } else {
        nextIdx = visible.length - 1;
      }
      const nextName = visible[nextIdx].name;
      if (e.shiftKey) {
        handleToggleSelect(activeSide, nextName, { range: true });
      }
      if (activeSide === "left") left = { ...left, cursorName: nextName };
      else right = { ...right, cursorName: nextName };
    } else if (e.key === " ") {
      if (activePane.cursorName) {
        e.preventDefault();
        handleToggleSelect(activeSide, activePane.cursorName);
        // Classic Total Commander behavior: Space toggles item and advances cursor by 1
        const idx = visible.findIndex((x) => x.name === activePane.cursorName);
        if (idx >= 0 && idx + 1 < visible.length) {
          const nextName = visible[idx + 1].name;
          if (activeSide === "left") left = { ...left, cursorName: nextName };
          else right = { ...right, cursorName: nextName };
        }
      }
    } else if (e.key === "Enter") {
      const entry = visible.find((x) => x.name === activePane.cursorName);
      if (entry) {
        e.preventDefault();
        handleOpenEntry(activeSide, entry);
      }
    } else if (e.key === "F3") {
      e.preventDefault();
      viewActiveFile();
    } else if (e.key === "F5") {
      e.preventDefault();
      if (otherPane.writable) copySelectedToOther();
    } else if (e.key === "F7") {
      e.preventDefault();
      if (activePane.writable) {
        mkdirName = "";
        mkdirOpen = true;
      }
    } else if (e.key === "F2" && e.shiftKey) {
      e.preventDefault();
      compareEnabled = !compareEnabled;
    } else if (e.key === "F2") {
      e.preventDefault();
      openRename();
    } else if (e.key === "Delete") {
      e.preventDefault();
      openDelete();
    }
  }

  const activeSel = $derived(getSelectedEntries(activePane));
  const hasActiveFile = $derived(activeSel.some((e) => !e.is_dir));
</script>

<svelte:window onkeydown={handleKeyDown} />

<div class="flex h-full min-h-0 w-full flex-col bg-background">
  <!-- Slim Top Bar -->
  <header class="flex h-11 shrink-0 items-center justify-between gap-2 border-b border-border bg-card px-3">
    <div class="flex items-center gap-2">
      <Columns2 class="h-4 w-4 text-muted-foreground" />
      <h1 class="text-xs font-semibold tracking-tight text-foreground">VFS Commander</h1>
      <span class="hidden text-[11px] text-muted-foreground sm:inline">
        Tab switches pane · Alt+F1/F2 switches VFS
      </span>
    </div>
    <div class="flex items-center gap-1.5">
      <Button
        variant={compareEnabled ? "default" : "outline"}
        size="xs"
        onclick={() => (compareEnabled = !compareEnabled)}
        title="Compare Left and Right directories (Shift+F2)"
      >
        <GitCompareArrows class="h-3.5 w-3.5" />
        Compare
      </Button>
      <Button variant="outline" size="xs" onclick={swapPanes} title="Swap left and right panes">
        <ArrowLeftRight class="h-3.5 w-3.5" />
        Swap
      </Button>
    </div>
  </header>

  <!-- 50 / 50 Dual Panes -->
  <div class="grid min-h-0 flex-1 grid-cols-2 divide-x divide-border overflow-hidden">
    <CommanderPane
      bind:this={leftPaneRef}
      side="left"
      active={activeSide === "left"}
      {graphs}
      graph={left.graph}
      node={left.node}
      path={left.path}
      writable={left.writable}
      exclusiveOwner={left.exclusiveOwner}
      entries={left.entries}
      loading={left.loading}
      error={left.error}
      selectedNames={left.selectedNames}
      cursorName={left.cursorName}
      compareMap={compareMaps.left}
      bind:pickerOpen={leftPickerOpen}
      bind:filterInputEl={leftFilterEl}
      onActivate={() => (activeSide = "left")}
      onSelectVfs={(g, n) => loadPane("left", g, n, "/")}
      onNavigate={(p) => loadPane("left", left.graph, left.node, p)}
      onRefresh={() => refreshSide("left")}
      onCursorChange={(n) => (left = { ...left, cursorName: n })}
      onToggleSelect={(n, opts) => handleToggleSelect("left", n, opts)}
      onOpenEntry={(entry) => handleOpenEntry("left", entry)}
      onContextMenuEntry={(entry, e) => openEntryContextMenu("left", entry, e)}
      onContextMenuPane={(e) => openPaneContextMenu("left", e)}
    />

    <CommanderPane
      bind:this={rightPaneRef}
      side="right"
      active={activeSide === "right"}
      {graphs}
      graph={right.graph}
      node={right.node}
      path={right.path}
      writable={right.writable}
      exclusiveOwner={right.exclusiveOwner}
      entries={right.entries}
      loading={right.loading}
      error={right.error}
      selectedNames={right.selectedNames}
      cursorName={right.cursorName}
      compareMap={compareMaps.right}
      bind:pickerOpen={rightPickerOpen}
      bind:filterInputEl={rightFilterEl}
      onActivate={() => (activeSide = "right")}
      onSelectVfs={(g, n) => loadPane("right", g, n, "/")}
      onNavigate={(p) => loadPane("right", right.graph, right.node, p)}
      onRefresh={() => refreshSide("right")}
      onCursorChange={(n) => (right = { ...right, cursorName: n })}
      onToggleSelect={(n, opts) => handleToggleSelect("right", n, opts)}
      onOpenEntry={(entry) => handleOpenEntry("right", entry)}
      onContextMenuEntry={(entry, e) => openEntryContextMenu("right", entry, e)}
      onContextMenuPane={(e) => openPaneContextMenu("right", e)}
    />
  </div>

  <!-- Total Commander Function Action Bar -->
  <footer class="flex h-10 shrink-0 items-center justify-between gap-2 overflow-x-auto border-t border-border bg-card px-2.5">
    <div class="flex items-center gap-1.5">
      <Button
        variant="outline"
        size="xs"
        disabled={!hasActiveFile}
        onclick={viewActiveFile}
        title="Preview focused file (F3)"
      >
        <Eye class="h-3.5 w-3.5" />
        <span class="hidden sm:inline">F3</span> View
      </Button>

      <Button
        variant="outline"
        size="xs"
        disabled={busy || activeSel.length === 0 || !otherPane.writable}
        onclick={copySelectedToOther}
        title={otherPane.writable
          ? `Copy to ${activeSide === "left" ? "Right" : "Left"} pane (F5)`
          : "Destination VFS is read-only"}
      >
        <Copy class="h-3.5 w-3.5" />
        <span class="hidden sm:inline">F5</span>
        {activeSide === "left" ? "Copy →" : "← Copy"}
      </Button>

      <Button
        variant="outline"
        size="xs"
        disabled={busy || !activePane.writable}
        onclick={() => {
          mkdirName = "";
          mkdirOpen = true;
        }}
        title={activePane.writable ? "New folder (F7)" : "Active VFS is read-only"}
      >
        <FolderPlus class="h-3.5 w-3.5" />
        <span class="hidden sm:inline">F7</span> New Folder
      </Button>

      <Button
        variant="outline"
        size="xs"
        disabled={busy || !activePane.writable || activeSel.length !== 1}
        onclick={openRename}
        title={activePane.writable ? "Rename item (F2)" : "Active VFS is read-only"}
      >
        <Pencil class="h-3.5 w-3.5" />
        <span class="hidden sm:inline">F2</span> Rename
      </Button>

      <Button
        variant="outline"
        size="xs"
        disabled={busy || !activePane.writable}
        onclick={() => uploadInput?.click()}
        title={activePane.writable ? "Upload files into active VFS" : "Active VFS is read-only"}
      >
        <Upload class="h-3.5 w-3.5" />
        Upload
      </Button>
      <input
        bind:this={uploadInput}
        type="file"
        multiple
        class="hidden"
        onchange={handleUploadFiles}
      />

      <Button
        variant="outline"
        size="xs"
        disabled={!hasActiveFile}
        onclick={downloadActiveFile}
        title="Download focused file"
      >
        <Download class="h-3.5 w-3.5" />
        Download
      </Button>

      <Button
        variant="outline"
        size="xs"
        disabled={busy || !activePane.writable || activeSel.length === 0}
        onclick={openDelete}
        title={activePane.writable ? "Delete selected items (Del)" : "Active VFS is read-only"}
        class={cn(activePane.writable && activeSel.length > 0 && "hover:border-destructive hover:text-destructive")}
      >
        <Trash2 class="h-3.5 w-3.5" />
        Delete
      </Button>
    </div>

    <div class="hidden shrink-0 text-[11px] text-muted-foreground md:block">
      Active: <span class="font-mono font-medium text-foreground">{activeSide === "left" ? "Left" : "Right"}</span>
    </div>
  </footer>
</div>

<FilePreviewDialog
  bind:open={previewTarget.open}
  graph={previewTarget.graph}
  node={previewTarget.node}
  path={previewTarget.path}
  filename={previewTarget.filename}
  size={previewTarget.size}
/>

<Dialog bind:open={mkdirOpen} title="New Folder" description={`Create inside ${activePane.graph} / ${activePane.node}:${activePane.path}`}>
  <Input
    bind:value={mkdirName}
    placeholder="folder-name"
    onkeydown={(e) => e.key === "Enter" && submitMkdir()}
  />
  {#snippet footer()}
    <Button variant="outline" size="sm" onclick={() => (mkdirOpen = false)}>Cancel</Button>
    <Button size="sm" onclick={submitMkdir} disabled={busy || !mkdirName.trim()}>Create</Button>
  {/snippet}
</Dialog>

<Dialog bind:open={renameOpen} title="Rename" description={`Rename '${renameFrom}'`}>
  <Input
    bind:value={renameTo}
    onkeydown={(e) => e.key === "Enter" && submitRename()}
  />
  {#snippet footer()}
    <Button variant="outline" size="sm" onclick={() => (renameOpen = false)}>Cancel</Button>
    <Button size="sm" onclick={submitRename} disabled={busy || !renameTo.trim()}>Rename</Button>
  {/snippet}
</Dialog>

<AlertDialog
  bind:open={deleteOpen}
  title={`Delete ${deleteTargets.length} item(s)?`}
  description={`Permanently delete ${deleteTargets.slice(0, 3).join(", ")}${deleteTargets.length > 3 ? ` and ${deleteTargets.length - 3} more` : ""} from ${activePane.graph} / ${activePane.node}?`}
  confirmLabel="Delete"
  destructive
  {busy}
  onConfirm={confirmDelete}
/>

<ContextMenu
  open={ctxMenu.open}
  x={ctxMenu.x}
  y={ctxMenu.y}
  items={ctxMenu.items}
  onClose={() => (ctxMenu = { ...ctxMenu, open: false })}
/>
