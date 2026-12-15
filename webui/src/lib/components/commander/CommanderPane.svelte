<script lang="ts">
  import {
    AlertCircle,
    ArrowUp,
    Check,
    ChevronDown,
    ChevronRight,
    Folder,
    Home,
    Lock,
    PenLine,
    RefreshCw,
    Search,
    Workflow,
    X,
  } from "@lucide/svelte";
  import Popover from "$lib/components/ui/Popover.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Badge from "$lib/components/ui/Badge.svelte";
  import NodeKindIcon from "$lib/components/NodeKindIcon.svelte";
  import FileTypeIcon from "$lib/components/FileTypeIcon.svelte";
  import type { GraphSummary, LsEntry } from "$lib/api";
  import { cn, formatBytes, formatDateTime } from "$lib/utils";

  export type DiffStatus = "same" | "only" | "diff" | null;

  interface Props {
    side: "left" | "right";
    active: boolean;
    graphs: GraphSummary[];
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
    compareMap: Map<string, DiffStatus> | null;
    pickerOpen?: boolean;
    filterInputEl?: HTMLInputElement | null;
    onActivate: () => void;
    onSelectVfs: (graph: string, node: string) => void;
    onNavigate: (path: string) => void;
    onRefresh: () => void;
    onCursorChange: (name: string | null) => void;
    onToggleSelect: (name: string, opts?: { range?: boolean; single?: boolean }) => void;
    onOpenEntry: (entry: LsEntry) => void;
    onContextMenuEntry: (entry: LsEntry, event: MouseEvent) => void;
    onContextMenuPane: (event: MouseEvent) => void;
  }

  let {
    side,
    active,
    graphs,
    graph,
    node,
    path,
    writable,
    exclusiveOwner,
    entries,
    loading,
    error,
    selectedNames,
    cursorName,
    compareMap,
    pickerOpen = $bindable(false),
    filterInputEl = $bindable(null),
    onActivate,
    onSelectVfs,
    onNavigate,
    onRefresh,
    onCursorChange,
    onToggleSelect,
    onOpenEntry,
    onContextMenuEntry,
    onContextMenuPane,
  }: Props = $props();

  let pickerSearch = $state("");
  let quickFilter = $state("");
  let regexMode = $state(false);
  let sortKey = $state<"name" | "size" | "modified">("name");
  let sortAsc = $state(true);
  let pickerInputEl: HTMLInputElement | null = $state(null);
  let listContainerEl: HTMLDivElement | null = $state(null);
  let editingPath = $state(false);
  let pathDraft = $state("");
  let pathInputEl: HTMLInputElement | null = $state(null);

  export function getVisibleEntries(): LsEntry[] {
    return visibleEntries;
  }

  export function startPathEdit() {
    if (!graph || !node) return;
    onActivate();
    pathDraft = path || "/";
    editingPath = true;
    queueMicrotask(() => {
      pathInputEl?.focus();
      pathInputEl?.select();
    });
  }

  function normalizeEditablePath(raw: string, currentPath: string): string {
    const cleaned = raw.trim().replaceAll("\\", "/");
    if (!cleaned || cleaned === "/") return "/";
    const isAbs = cleaned.startsWith("/");
    const baseSegs = isAbs ? [] : currentPath.split("/").filter(Boolean);
    for (const seg of cleaned.split("/")) {
      if (!seg || seg === ".") continue;
      if (seg === "..") {
        baseSegs.pop();
      } else {
        baseSegs.push(seg);
      }
    }
    return baseSegs.length === 0 ? "/" : `/${baseSegs.join("/")}`;
  }

  function commitPathEdit() {
    if (!editingPath) return;
    const target = normalizeEditablePath(pathDraft, path || "/");
    editingPath = false;
    if (target !== (path || "/")) {
      onNavigate(target);
    }
  }

  function cancelPathEdit() {
    editingPath = false;
  }

  $effect(() => {
    if (!active || !cursorName || !listContainerEl) return;
    const rows = listContainerEl.querySelectorAll<HTMLTableRowElement>("tr[data-entry-name]");
    for (const row of rows) {
      if (row.dataset.entryName === cursorName) {
        row.scrollIntoView({ block: "nearest" });
        break;
      }
    }
  });

  const regexCompileResult = $derived.by(() => {
    const q = quickFilter.trim();
    if (!regexMode || !q) return { regex: null as RegExp | null, invalid: false };
    try {
      return { regex: new RegExp(q, "i"), invalid: false };
    } catch {
      return { regex: null as RegExp | null, invalid: true };
    }
  });
  const compiledFilterRegex = $derived(regexCompileResult.regex);
  const regexInvalid = $derived(regexCompileResult.invalid);

  $effect(() => {
    if (pickerOpen) {
      pickerSearch = "";
      setTimeout(() => pickerInputEl?.focus(), 20);
    }
  });

  // Clear directory quick-filter & exit path edit mode when navigating to a new folder
  let prevPath = "";
  $effect(() => {
    const key = `${graph}:${node}:${path}`;
    if (key !== prevPath) {
      prevPath = key;
      quickFilter = "";
      editingPath = false;
    }
  });

  const breadcrumbs = $derived.by(() => {
    const segs = path.split("/").filter(Boolean);
    const out: { label: string; target: string }[] = [{ label: "/", target: "/" }];
    let acc = "";
    for (const s of segs) {
      acc += `/${s}`;
      out.push({ label: s, target: acc });
    }
    return out;
  });

  const parentPath = $derived.by(() => {
    const segs = path.split("/").filter(Boolean);
    if (segs.length === 0) return null;
    segs.pop();
    return segs.length === 0 ? "/" : `/${segs.join("/")}`;
  });

  const visibleEntries = $derived.by(() => {
    const q = quickFilter.trim().toLowerCase();
    const list = q
      ? entries.filter((e) => {
          if (regexMode) {
            if (!compiledFilterRegex) return true;
            return compiledFilterRegex.test(e.name);
          }
          return e.name.toLowerCase().includes(q);
        })
      : [...entries];
    list.sort((a, b) => {
      if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
      let cmp = 0;
      if (sortKey === "name") {
        cmp = a.name.localeCompare(b.name, undefined, { sensitivity: "base" });
      } else if (sortKey === "size") {
        cmp = (a.size ?? -1) - (b.size ?? -1);
      } else {
        cmp = (a.modified_ms ?? 0) - (b.modified_ms ?? 0);
      }
      return sortAsc ? cmp : -cmp;
    });
    return list;
  });

  const filteredPickerGroups = $derived.by(() => {
    const q = pickerSearch.trim().toLowerCase();
    return graphs
      .map((g) => ({
        graph: g,
        nodes: g.nodes.filter(
          (n) =>
            !q ||
            g.name.toLowerCase().includes(q) ||
            n.id.toLowerCase().includes(q) ||
            n.kind.toLowerCase().includes(q),
        ),
      }))
      .filter((grp) => grp.nodes.length > 0);
  });

  const currentNodeKind = $derived(
    graphs.find((g) => g.name === graph)?.nodes.find((n) => n.id === node)?.kind ?? "",
  );

  const totalBytes = $derived(
    visibleEntries.reduce((acc, e) => acc + (e.size ?? 0), 0),
  );

  function toggleSort(key: "name" | "size" | "modified") {
    if (sortKey === key) {
      sortAsc = !sortAsc;
    } else {
      sortKey = key;
      sortAsc = true;
    }
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<section
  onmousedown={onActivate}
  class={cn(
    "flex h-full min-h-0 min-w-0 flex-1 flex-col bg-background transition-colors",
    active && "ring-1 ring-inset ring-ring/55",
  )}
>
  <!-- Top Bar: Single Unified VFS Picker (Graph / Node) + Filter + Refresh -->
  <div
    class={cn(
      "flex h-10 shrink-0 items-center justify-between gap-2 border-b border-border px-2.5",
      active ? "bg-card" : "bg-muted/35",
    )}
  >
    <div class="flex min-w-0 flex-1 items-center gap-1.5">
      <Popover bind:open={pickerOpen} align="start" contentClass="w-76 p-0">
        {#snippet trigger({ props })}
          <button
            type="button"
            {...props}
            title={`Switch VFS (${side === "left" ? "Alt+F1" : "Alt+F2"})`}
            class={cn(
              "inline-flex h-7 max-w-[260px] items-center gap-1.5 rounded-md border px-2 text-xs font-medium transition-colors cursor-pointer",
              active
                ? "border-ring/50 bg-background text-foreground shadow-2xs"
                : "border-input bg-background/80 text-muted-foreground hover:text-foreground",
            )}
          >
            <span class="inline-flex min-w-0 items-center gap-1.5 font-mono">
              {#if graph && node}
                {#if currentNodeKind}
                  <NodeKindIcon kind={currentNodeKind} colored class="h-3.5 w-3.5" />
                {/if}
                <span class="truncate">
                  <span class="text-muted-foreground">{graph}</span>
                  <span class="mx-1 text-muted-foreground/60">/</span>
                  <span class="font-semibold text-foreground">{node}</span>
                </span>
              {:else}
                Select VFS...
              {/if}
            </span>
            <ChevronDown class="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          </button>
        {/snippet}

        <div class="flex items-center gap-2 border-b border-border px-2.5 py-2">
          <Search class="h-3.5 w-3.5 text-muted-foreground" />
          <input
            bind:this={pickerInputEl}
            bind:value={pickerSearch}
            placeholder="Filter Graph or VFS node..."
            class="w-full bg-transparent text-xs outline-none placeholder:text-muted-foreground"
          />
        </div>
        <div class="max-h-80 overflow-y-auto p-1">
          {#each filteredPickerGroups as grp (grp.graph.name)}
            <div class="flex items-center gap-1.5 px-2 pb-1 pt-2 font-mono text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
              <Workflow class="h-3 w-3" />
              {grp.graph.name}
            </div>
            {#each grp.nodes as n (n.id)}
              {@const isCurrent = grp.graph.name === graph && n.id === node}
              <button
                type="button"
                onclick={() => {
                  pickerOpen = false;
                  onSelectVfs(grp.graph.name, n.id);
                }}
                class={cn(
                  "flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-xs transition-colors cursor-pointer",
                  isCurrent ? "bg-accent font-medium text-foreground" : "hover:bg-accent/70",
                )}
              >
                <div class="flex min-w-0 items-center gap-1.5">
                  <span class="flex h-3.5 w-3.5 shrink-0 items-center justify-center">
                    {#if isCurrent}
                      <Check class="h-3.5 w-3.5 text-primary" />
                    {:else}
                      <NodeKindIcon kind={n.kind} colored class="h-3.5 w-3.5" />
                    {/if}
                  </span>
                  <span class="truncate font-mono">{n.id}</span>
                  <span class="truncate text-[10px] text-muted-foreground">{n.kind}</span>
                </div>
                <div class="flex shrink-0 items-center gap-1">
                  {#if n.exclusive_owner}
                    <Lock class="h-3 w-3 text-muted-foreground" />
                  {/if}
                  {#if n.is_terminal}
                    <Badge variant="secondary" class="text-[9px]">output</Badge>
                  {/if}
                  {#if n.writable}
                    <Badge variant="success" class="text-[9px]">RW</Badge>
                  {/if}
                </div>
              </button>
            {/each}
          {/each}
          {#if filteredPickerGroups.length === 0}
            <div class="px-3 py-6 text-center text-xs text-muted-foreground">
              No VFS nodes available
            </div>
          {/if}
        </div>
      </Popover>

      {#if exclusiveOwner}
        <Badge variant="outline" class="hidden gap-1 text-[10px] text-muted-foreground xl:inline-flex">
          <Lock class="h-2.5 w-2.5" />
          RO
        </Badge>
      {:else if graph && node && writable}
        <Badge variant="success" class="hidden gap-1 text-[10px] sm:inline-flex">
          <PenLine class="h-2.5 w-2.5" />
          RW
        </Badge>
      {:else if graph && node}
        <Badge variant="outline" class="hidden gap-1 text-[10px] text-muted-foreground sm:inline-flex">
          <Lock class="h-2.5 w-2.5" />
          Read-only
        </Badge>
      {/if}
    </div>

    <div class="flex shrink-0 items-center gap-1">
      <div class="relative w-32 sm:w-44">
        <Search class="pointer-events-none absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-muted-foreground" />
        <input
          bind:this={filterInputEl}
          bind:value={quickFilter}
          placeholder={regexMode ? "Regex (/)" : "Filter (/)"}
          aria-invalid={regexInvalid}
          title={regexInvalid ? "Invalid regular expression" : undefined}
          onkeydown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              if (quickFilter) quickFilter = "";
              else filterInputEl?.blur();
            } else if (e.key === "ArrowDown" || e.key === "Enter") {
              filterInputEl?.blur();
            }
          }}
          class={cn(
            "h-7 w-full rounded-md border bg-background pl-6 pr-12 text-[11px] outline-none focus:ring-1",
            regexInvalid
              ? "border-destructive text-destructive focus:ring-destructive"
              : "border-input focus:ring-ring",
          )}
        />
        <div class="absolute right-1 top-1/2 flex -translate-y-1/2 items-center gap-0.5">
          {#if quickFilter}
            <button
              type="button"
              onclick={() => (quickFilter = "")}
              title="Clear filter"
              class="rounded p-0.5 text-muted-foreground hover:text-foreground cursor-pointer"
            >
              <X class="h-3 w-3" />
            </button>
          {/if}
          <button
            type="button"
            onclick={() => (regexMode = !regexMode)}
            title={regexMode ? "Regex filter enabled (click for plain text)" : "Enable regex filter"}
            class={cn(
              "rounded px-1 py-0.5 font-mono text-[10px] font-semibold transition-colors cursor-pointer",
              regexMode
                ? "bg-primary text-primary-foreground"
                : "text-muted-foreground hover:bg-accent hover:text-foreground",
            )}
          >
            .*
          </button>
        </div>
      </div>
      <Button
        variant="ghost"
        size="icon-sm"
        onclick={onRefresh}
        disabled={loading || !graph || !node}
        title="Refresh directory"
      >
        <RefreshCw class={cn("h-3.5 w-3.5 text-muted-foreground", loading && "animate-spin")} />
      </Button>
    </div>
  </div>

  <!-- Editable Address Bar (Breadcrumbs <-> Direct Path Input, Ctrl+L) -->
  <div class="flex h-8 shrink-0 items-center gap-1 border-b border-border bg-muted/20 px-2 text-xs">
    <Button
      variant="ghost"
      size="icon-xs"
      disabled={!parentPath}
      onclick={() => parentPath && onNavigate(parentPath)}
      title="Parent directory (Backspace)"
    >
      <ArrowUp class="h-3.5 w-3.5" />
    </Button>
    {#if editingPath}
      <input
        bind:this={pathInputEl}
        bind:value={pathDraft}
        spellcheck="false"
        placeholder="/path/to/folder"
        onkeydown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            commitPathEdit();
          } else if (e.key === "Escape") {
            e.preventDefault();
            cancelPathEdit();
          }
        }}
        onblur={cancelPathEdit}
        class="h-6 min-w-0 flex-1 rounded-md border border-ring bg-background px-2 font-mono text-[11px] text-foreground outline-none ring-1 ring-ring/40"
      />
    {:else}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <!-- svelte-ignore a11y_click_events_have_key_events -->
      <div
        onclick={(e) => {
          if (e.target === e.currentTarget) startPathEdit();
        }}
        ondblclick={startPathEdit}
        title="Click empty area or press Ctrl+L to edit path"
        class={cn(
          "group/addr flex h-6 min-w-0 flex-1 items-center gap-0.5 rounded-md border border-transparent px-1 font-mono text-[11px] transition-colors",
          graph && node && "cursor-text hover:border-border/80 hover:bg-background/70",
        )}
      >
        <div
          onclick={(e) => {
            if (e.target === e.currentTarget) startPathEdit();
          }}
          class="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto"
        >
          {#each breadcrumbs as crumb, idx (crumb.target)}
            {#if idx > 0}
              <ChevronRight class="h-3 w-3 shrink-0 text-muted-foreground/60" />
            {/if}
            <button
              type="button"
              onclick={(e) => {
                e.stopPropagation();
                onNavigate(crumb.target);
              }}
              class={cn(
                "inline-flex items-center gap-1 rounded px-1.5 py-0.5 transition-colors cursor-pointer whitespace-nowrap",
                idx === breadcrumbs.length - 1
                  ? "font-semibold text-foreground hover:bg-accent"
                  : "text-muted-foreground hover:bg-accent hover:text-foreground",
              )}
            >
              {#if idx === 0}
                <Home class="h-3 w-3" />
              {:else}
                {crumb.label}
              {/if}
            </button>
          {/each}
        </div>
        {#if graph && node}
          <button
            type="button"
            onclick={(e) => {
              e.stopPropagation();
              startPathEdit();
            }}
            title="Edit path (Ctrl+L)"
            class="ml-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded text-muted-foreground/60 opacity-0 transition-opacity hover:bg-accent hover:text-foreground group-hover/addr:opacity-100 focus:opacity-100 cursor-pointer"
          >
            <PenLine class="h-3 w-3" />
          </button>
        {/if}
      </div>
    {/if}
  </div>

  <!-- High-Density File Table -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    bind:this={listContainerEl}
    oncontextmenu={(e) => {
      e.preventDefault();
      onActivate();
      onContextMenuPane(e);
    }}
    class="min-h-0 flex-1 overflow-y-auto"
  >
    {#if !graph || !node}
      <div class="flex h-full items-center justify-center p-6 text-xs text-muted-foreground">
        Select a Graph / VFS node above to browse.
      </div>
    {:else if error}
      <div class="m-3 flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 p-3 text-xs text-destructive">
        <AlertCircle class="mt-0.5 h-4 w-4 shrink-0" />
        <div class="min-w-0 break-words">{error}</div>
      </div>
    {:else}
      <table class="w-full border-collapse text-xs select-none">
        <thead class="sticky top-0 z-10 border-b border-border bg-card/95 text-[11px] text-muted-foreground backdrop-blur-xs">
          <tr>
            <th class="w-7 px-2 py-1.5 text-left font-medium"></th>
            <th class="px-2 py-1.5 text-left font-medium">
              <button
                type="button"
                onclick={() => toggleSort("name")}
                class="inline-flex items-center gap-1 hover:text-foreground cursor-pointer"
              >
                Name {sortKey === "name" ? (sortAsc ? "↑" : "↓") : ""}
              </button>
            </th>
            <th class="w-24 px-2 py-1.5 text-right font-medium">
              <button
                type="button"
                onclick={() => toggleSort("size")}
                class="inline-flex items-center gap-1 hover:text-foreground cursor-pointer"
              >
                Size {sortKey === "size" ? (sortAsc ? "↑" : "↓") : ""}
              </button>
            </th>
            <th class="hidden w-36 px-2.5 py-1.5 text-right font-medium lg:table-cell">
              <button
                type="button"
                onclick={() => toggleSort("modified")}
                class="inline-flex items-center gap-1 hover:text-foreground cursor-pointer"
              >
                Modified {sortKey === "modified" ? (sortAsc ? "↑" : "↓") : ""}
              </button>
            </th>
          </tr>
        </thead>
        <tbody class="divide-y divide-border/40">
          {#if parentPath}
            <tr
              ondblclick={() => onNavigate(parentPath)}
              class="cursor-pointer hover:bg-accent/50"
            >
              <td class="px-2 py-1"></td>
              <td colspan="3" class="px-2 py-1 font-mono text-muted-foreground">
                <div class="flex items-center gap-2">
                  <Folder class="h-3.5 w-3.5 text-amber-500/80" />
                  <span>..</span>
                </div>
              </td>
            </tr>
          {/if}

          {#each visibleEntries as entry (entry.name)}
            {@const isSelected = selectedNames.has(entry.name)}
            {@const isCursor = active && cursorName === entry.name}
            {@const diff = compareMap?.get(entry.name) ?? null}
            <tr
              data-entry-name={entry.name}
              onclick={(e) => {
                onCursorChange(entry.name);
                if (e.ctrlKey || e.metaKey) {
                  onToggleSelect(entry.name);
                } else if (e.shiftKey) {
                  onToggleSelect(entry.name, { range: true });
                } else {
                  onToggleSelect(entry.name, { single: true });
                }
              }}
              oncontextmenu={(e) => {
                e.preventDefault();
                e.stopPropagation();
                onActivate();
                onContextMenuEntry(entry, e);
              }}
              ondblclick={() => onOpenEntry(entry)}
              class={cn(
                "cursor-pointer transition-colors",
                isCursor && "bg-accent",
                !isCursor && isSelected && "bg-primary/10",
                !isCursor && !isSelected && diff === "only" && "bg-emerald-500/8",
                !isCursor && !isSelected && diff === "diff" && "bg-amber-500/10",
                !isCursor && !isSelected && "hover:bg-accent/45",
              )}
            >
              <td class="px-2 py-1">
                <input
                  type="checkbox"
                  checked={isSelected}
                  onclick={(e) => {
                    e.stopPropagation();
                    onCursorChange(entry.name);
                    onToggleSelect(entry.name);
                  }}
                  aria-label={`Select ${entry.name}`}
                  class="h-3.5 w-3.5 rounded border-input accent-primary cursor-pointer"
                />
              </td>
              <td class="max-w-0 px-2 py-1">
                <div class="flex items-center gap-2">
                  <FileTypeIcon name={entry.name} isDir={entry.is_dir} />
                  <span
                    class={cn(
                      "truncate font-mono",
                      entry.is_dir ? "font-medium text-foreground" : "text-foreground/90",
                    )}
                    title={entry.name}
                  >
                    {entry.name}
                  </span>
                  {#if diff === "only"}
                    <span class="shrink-0 rounded bg-emerald-500/15 px-1 text-[9px] font-medium text-emerald-700 dark:text-emerald-400">
                      only here
                    </span>
                  {:else if diff === "diff"}
                    <span class="shrink-0 rounded bg-amber-500/15 px-1 text-[9px] font-medium text-amber-700 dark:text-amber-400">
                      diff size
                    </span>
                  {/if}
                </div>
              </td>
              <td class="whitespace-nowrap px-2 py-1 text-right font-mono text-[11px] text-muted-foreground">
                {entry.is_dir ? "<DIR>" : formatBytes(entry.size)}
              </td>
              <td class="hidden whitespace-nowrap px-2.5 py-1 text-right font-mono text-[11px] text-muted-foreground lg:table-cell">
                {formatDateTime(entry.modified_ms)}
              </td>
            </tr>
          {/each}

          {#if !loading && visibleEntries.length === 0}
            <tr>
              <td colspan="4" class="py-10 text-center text-xs text-muted-foreground">
                {quickFilter ? "No matching entries" : "Empty directory"}
              </td>
            </tr>
          {/if}
        </tbody>
      </table>
    {/if}
  </div>

  <!-- Clean Status Footer -->
  <div class="flex h-7 shrink-0 items-center justify-between border-t border-border bg-card px-2.5 text-[11px] text-muted-foreground">
    <span>
      {#if selectedNames.size > 0}
        {selectedNames.size} selected ·
      {/if}
      {visibleEntries.length} item{visibleEntries.length === 1 ? "" : "s"}
      {#if totalBytes > 0}
        · {formatBytes(totalBytes)}
      {/if}
    </span>
    <span class="font-mono text-[10px]">
      {writable ? "Read / Write" : "Read-only"}
    </span>
  </div>
</section>
