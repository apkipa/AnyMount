<script lang="ts">
  import { toast } from "svelte-sonner";
  import {
    ArrowDown,
    ArrowUp,
    ArrowUpRight,
    BookOpen,
    Check,
    ChevronDown,
    ChevronRight,
    Code2,
    Copy,
    Eye,
    EyeOff,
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
  import PathRulesEditor from "./PathRulesEditor.svelte";
  import ScriptEditorDialog from "./ScriptEditorDialog.svelte";
  import {
    api,
    type GraphDoc,
    type GraphNodeSummary,
    type GraphStatsResponse,
    type NodeMetric,
    type ParamDescriptor,
    type ScriptsResponseDto,
    type SinkRuntime,
  } from "$lib/api";
  import {
    applyBackendSchema,
    cloneDoc,
    formatMetricValue,
    generateUniqueId,
    getArchiveFormats,
    getNodeInputs,
    getNodeMeta,
    getSchemaRevision,
    getWasmPlugins,
    renameNodeInScope,
    renameSinkInDoc,
    type FieldSpec,
  } from "$lib/schema";
  import { cn, copyToClipboard } from "$lib/utils";

  interface Props {
    active: boolean;
    dark?: boolean;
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
    dark = false,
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
  let advancedOpen = $state(false);
  let pluginAdvancedOpen = $state(false);
  let revealedSecrets = $state<Record<string, boolean>>({});
  let customInputFields = $state<Record<string, boolean>>({});
  let scriptsInfo = $state<ScriptsResponseDto | null>(null);
  let lastFetchedScriptsRev = -1;
  let scriptModalOpen = $state(false);
  let scriptModalReadonly = $state(false);
  let scriptModalCanFork = $state(false);
  let scriptModalTitle = $state("Script Editor");
  let scriptModalSubtitle = $state("");
  let scriptModalValue = $state("");
  let scriptModalFieldKey = $state("script");

  async function refreshScriptsInfo(alsoRefreshSchema = false) {
    try {
      const [info, schema] = await Promise.all([
        api.listScripts(),
        alsoRefreshSchema ? api.schema() : Promise.resolve(null),
      ]);
      scriptsInfo = info;
      if (schema) applyBackendSchema(schema);
      lastFetchedScriptsRev = getSchemaRevision();
    } catch {
      // Ignore if daemon disconnected or script feature disabled.
    }
  }

  $effect(() => {
    renameDraft = itemId;
  });

  // Reset local string drafts & collapsible state when switching graph/subgraph/node
  $effect(() => {
    const _key = `${graphName}::${subgraphId ?? ""}::${selectedFlowId}`;
    listDrafts = {};
    promotedDrafts = {};
    advancedOpen = false;
    pluginAdvancedOpen = false;
    revealedSecrets = {};
    customInputFields = {};
  });

  // Lazily fetch & refresh script presets whenever inspecting unpack_script or schema changes via SSE.
  $effect(() => {
    const rev = getSchemaRevision();
    if (nodeSpec?.kind === "unpack_script" && (!scriptsInfo || rev !== lastFetchedScriptsRev)) {
      lastFetchedScriptsRev = rev;
      refreshScriptsInfo(false);
    }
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

  const targetParams = $derived(isSink ? (sinkSpec?.params ?? {}) : (nodeSpec?.params ?? {}));
  const archiveFormats = $derived(getArchiveFormats());
  const wasmPlugins = $derived(getWasmPlugins());

  type ScriptSourceMode = "preset" | "inline" | "file";
  const scriptSourceMode = $derived.by<ScriptSourceMode>(() => {
    if (nodeSpec?.kind !== "unpack_script") return "preset";
    if (typeof targetParams.script === "string") return "inline";
    if (typeof targetParams.script_file === "string") return "file";
    return "preset";
  });

  const activePresetInfo = $derived.by(() => {
    if (nodeSpec?.kind !== "unpack_script" || typeof targetParams.preset !== "string") return null;
    return scriptsInfo?.presets.find((p) => p.id === targetParams.preset) ?? null;
  });

  function sourceHasSuffixHeader(src: string): boolean {
    for (const line of src.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      if (!trimmed.startsWith("//!")) break;
      const body = trimmed.slice(3).trim();
      if (/^@suffix(?:es)?\b/.test(body)) return true;
    }
    return false;
  }

  function switchScriptMode(nextMode: ScriptSourceMode) {
    if (nextMode === scriptSourceMode) return;
    mutateTargetParams((params) => {
      if (nextMode === "preset") {
        delete params.script;
        delete params.script_file;
        const firstId =
          scriptsInfo?.presets[0]?.id ??
          meta?.fields.find((f) => f.key === "preset")?.options?.[0]?.value ??
          "cri_afs2";
        params.preset = firstId;
        if (params.suffix === ".pak") delete params.suffix;
      } else if (nextMode === "inline") {
        const prevPreset =
          typeof params.preset === "string"
            ? scriptsInfo?.presets.find((p) => p.id === params.preset)
            : null;
        delete params.preset;
        delete params.script_file;
        const nextSrc =
          prevPreset?.source ??
          '// Rhai TOC extractor script\n// emit_slice("entry.bin", 0, archive_size);\n';
        params.script = nextSrc;
        if (!params.suffix && !params.suffixes && !sourceHasSuffixHeader(nextSrc)) {
          params.suffix = prevPreset?.suffixes[0] ?? ".pak";
        }
      } else {
        delete params.preset;
        delete params.script;
        params.script_file = "scripts/unpack.rhai";
      }
    });
  }

  function openScriptModal(opts: {
    title: string;
    subtitle?: string;
    value: string;
    readonly?: boolean;
    canFork?: boolean;
    fieldKey?: string;
  }) {
    if (!scriptsInfo) refreshScriptsInfo(false);
    scriptModalTitle = opts.title;
    scriptModalSubtitle = opts.subtitle ?? "";
    scriptModalValue = opts.value;
    scriptModalReadonly = Boolean(opts.readonly);
    scriptModalCanFork = Boolean(opts.canFork);
    scriptModalFieldKey = opts.fieldKey ?? "script";
    scriptModalOpen = true;
  }

  function forkPresetToInline(source: string) {
    mutateTargetParams((params) => {
      const prevPreset =
        typeof params.preset === "string"
          ? scriptsInfo?.presets.find((p) => p.id === params.preset)
          : null;
      delete params.preset;
      delete params.script_file;
      params.script = source;
      if (!params.suffix && !params.suffixes && !sourceHasSuffixHeader(source) && prevPreset?.suffixes[0]) {
        params.suffix = prevPreset.suffixes[0];
      }
    });
    toast.success("Forked preset into inline script");
  }

  async function deleteSelectedUserPreset(id: string) {
    try {
      await api.deleteScript(id);
      toast.success(`Deleted user preset '${id}'`);
      await refreshScriptsInfo(true);
      const stillExists = scriptsInfo?.presets.some((p) => p.id === id);
      if (!stillExists && targetParams.preset === id) {
        const fallback = scriptsInfo?.presets[0]?.id;
        setParam("preset", fallback);
      }
    } catch (e) {
      toast.error(String(e));
    }
  }

  function getDefaultFormatIds(): string[] {
    return archiveFormats
      .filter((f) => f.default_enabled !== false)
      .map((f) => f.id);
  }

  const activeWasmPlugin = $derived.by(() => {
    if (isSink || nodeSpec?.kind !== "wasm") return null;
    const plugId = typeof targetParams.plugin === "string" ? targetParams.plugin : "";
    if (!plugId) return null;
    const found = wasmPlugins.find((p) => p.id === plugId) ?? null;
    return found && (found.params?.length ?? 0) > 0 ? found : null;
  });

  const activeWasmBasicParams = $derived(
    (activeWasmPlugin?.params ?? []).filter((p) => !p.advanced),
  );
  const activeWasmAdvancedParams = $derived(
    (activeWasmPlugin?.params ?? []).filter((p) => p.advanced),
  );

  function getPluginParamValue(p: ParamDescriptor): unknown {
    const bag = targetParams.params;
    if (bag && typeof bag === "object" && p.key in (bag as Record<string, unknown>)) {
      return (bag as Record<string, unknown>)[p.key];
    }
    return p.default;
  }

  function setPluginParamValue(p: ParamDescriptor, value: unknown) {
    mutateTargetParams((params) => {
      const bag =
        params.params && typeof params.params === "object"
          ? { ...(params.params as Record<string, unknown>) }
          : {};
      const isEmpty =
        value === undefined ||
        value === null ||
        value === "" ||
        (Array.isArray(value) && value.length === 0);
      const matchesDefault =
        p.default !== undefined &&
        ((Array.isArray(p.default) &&
          Array.isArray(value) &&
          p.default.length === value.length &&
          p.default.every((v, i) => v === value[i])) ||
          (!Array.isArray(p.default) && value === p.default));
      if (isEmpty || matchesDefault) {
        delete bag[p.key];
      } else {
        bag[p.key] = value;
      }
      if (Object.keys(bag).length === 0) {
        delete params.params;
      } else {
        params.params = bag;
      }
    });
  }

  const activeFormatsWithOptions = $derived.by(() => {
    if (isSink || nodeSpec?.kind !== "unpack") return [];
    const activeIds = Array.isArray(targetParams.formats)
      ? (targetParams.formats as string[])
      : getDefaultFormatIds();
    return archiveFormats.filter(
      (f) => activeIds.includes(f.id) && (f.params?.length ?? 0) > 0,
    );
  });

  function getFormatOptionValue(formatId: string, key: string, defaultVal: unknown): string {
    const all = targetParams.format_options;
    if (all && typeof all === "object") {
      const sub = (all as Record<string, unknown>)[formatId];
      if (sub && typeof sub === "object" && key in (sub as Record<string, unknown>)) {
        const v = (sub as Record<string, unknown>)[key];
        if (v !== undefined && v !== null) return String(v);
      }
    }
    return defaultVal != null ? String(defaultVal) : "";
  }

  function setFormatOptionValue(
    formatId: string,
    key: string,
    value: string,
    defaultVal: unknown,
  ) {
    mutateTargetParams((params) => {
      const prevAll =
        params.format_options && typeof params.format_options === "object"
          ? { ...(params.format_options as Record<string, Record<string, unknown>>) }
          : {};
      const prevFmt =
        prevAll[formatId] && typeof prevAll[formatId] === "object"
          ? { ...prevAll[formatId] }
          : {};
      const defStr = defaultVal != null ? String(defaultVal) : "";
      if (!value || value === defStr) {
        delete prevFmt[key];
      } else {
        prevFmt[key] = value;
      }
      if (Object.keys(prevFmt).length === 0) {
        delete prevAll[formatId];
      } else {
        prevAll[formatId] = prevFmt;
      }
      if (Object.keys(prevAll).length === 0) {
        delete params.format_options;
      } else {
        params.format_options = prevAll;
      }
    });
  }

  function toggleListOption(key: string, optVal: string) {
    mutateTargetParams((params) => {
      const isUnpackFormats = nodeSpec?.kind === "unpack" && key === "formats";
      const defaults = isUnpackFormats ? getDefaultFormatIds() : [];
      const cur = Array.isArray(params[key])
        ? [...(params[key] as string[])]
        : [...defaults];
      const idx = cur.indexOf(optVal);
      if (idx >= 0) cur.splice(idx, 1);
      else cur.push(optVal);
      const matchesDefault =
        isUnpackFormats &&
        cur.length === defaults.length &&
        defaults.every((d) => cur.includes(d));
      if (cur.length === 0 || matchesDefault) delete params[key];
      else params[key] = cur;
    });
  }

  function addListTag(key: string, raw: string) {
    const token = raw.trim();
    if (!token) {
      listDrafts = { ...listDrafts, [key]: "" };
      return;
    }
    mutateTargetParams((params) => {
      const cur = Array.isArray(params[key]) ? [...(params[key] as string[])] : [];
      if (!cur.includes(token)) cur.push(token);
      params[key] = cur;
    });
    listDrafts = { ...listDrafts, [key]: "" };
  }

  function removeListTag(key: string, tag: string) {
    mutateTargetParams((params) => {
      const cur = Array.isArray(params[key])
        ? (params[key] as string[]).filter((item) => item !== tag)
        : [];
      if (cur.length === 0) delete params[key];
      else params[key] = cur;
    });
  }

  function isFieldVisible(field: FieldSpec): boolean {
    const kind = isSink ? sinkSpec?.kind : nodeSpec?.kind;
    if (kind === "unpack_script") {
      // Handled by the dedicated 3-mode Script Source selector
      if (field.key === "preset" || field.key === "script" || field.key === "script_file") {
        return false;
      }
      if (targetParams.detect === "magic" && (field.key === "suffix" || field.key === "suffixes" || field.key === "match_case")) {
        return false;
      }
    }
    if (kind === "unpack") {
      if (targetParams.detect === "magic" && (field.key === "suffixes" || field.key === "match_case")) {
        return false;
      }
    }
    return true;
  }

  const visibleFields = $derived(meta ? meta.fields.filter(isFieldVisible) : []);
  const basicFields = $derived(visibleFields.filter((f) => !f.advanced));
  const advancedFields = $derived(visibleFields.filter((f) => f.advanced));
  const advancedCustomizedCount = $derived.by(() => {
    let count = 0;
    for (const f of advancedFields) {
      const v = targetParams[f.key];
      if (v === undefined) continue;
      if (f.defaultValue !== undefined && v === f.defaultValue) continue;
      count += 1;
    }
    return count;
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

{#snippet renderField(field: FieldSpec)}
  {@const currentVal = targetParams[field.key]}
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
      <div class="flex min-h-4 items-center justify-between gap-2">
        <label for={`f-${field.key}`} class="text-[11px] font-medium text-muted-foreground">
          {field.label}
        </label>
        <div class="flex items-center gap-1.5">
          {#if field.type === "string_list" && field.options}
            {#if Array.isArray(currentVal) && currentVal.length > 0}
              <button
                type="button"
                onclick={() => setParam(field.key, undefined)}
                class="text-[10px] leading-4 text-muted-foreground hover:text-foreground cursor-pointer"
              >
                Reset default
              </button>
            {:else if nodeSpec?.kind === "unpack" && field.key === "formats"}
              <span class="text-[10px] leading-4 text-emerald-700/80 dark:text-emerald-400/80">
                Built-in defaults
              </span>
            {/if}
          {/if}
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
      {:else if field.type === "string_list" && field.options}
        <!-- Multi-select toggle chips (e.g. unpack.formats built-ins + script presets) -->
        {@const isUnpackFormats = nodeSpec?.kind === "unpack" && field.key === "formats"}
        {@const selected = Array.isArray(currentVal)
          ? (currentVal as string[])
          : isUnpackFormats
            ? getDefaultFormatIds()
            : []}
        <div class="flex flex-wrap gap-1.5">
          {#each field.options as opt (opt.value)}
            {@const isOn = selected.includes(opt.value)}
            {@const fmtInfo =
              field.key === "formats"
                ? archiveFormats.find((f) => f.id === opt.value)
                : undefined}
            {@const isPreset = fmtInfo ? fmtInfo.default_enabled === false : opt.label.includes("[preset]")}
            <button
              type="button"
              aria-pressed={isOn}
              onclick={() => toggleListOption(field.key, opt.value)}
              title={opt.label}
              class={cn(
                "inline-flex items-center gap-1.5 rounded-md border px-2 py-1 text-[11px] font-medium transition-colors cursor-pointer",
                isOn
                  ? isPreset
                    ? "border-violet-500/60 bg-violet-500/15 text-violet-700 dark:text-violet-300"
                    : "border-emerald-500/60 bg-emerald-500/15 text-emerald-700 dark:text-emerald-300"
                  : "border-border bg-background text-muted-foreground hover:border-foreground/30 hover:text-foreground",
              )}
            >
              <span
                class={cn(
                  "inline-flex h-3 w-3 shrink-0 items-center justify-center rounded-[3px] border transition-colors",
                  isOn
                    ? isPreset
                      ? "border-violet-600 bg-violet-600 text-white dark:border-violet-400 dark:bg-violet-500 dark:text-zinc-950"
                      : "border-emerald-600 bg-emerald-600 text-white dark:border-emerald-400 dark:bg-emerald-500 dark:text-zinc-950"
                    : "border-muted-foreground/45 bg-transparent",
                )}
              >
                <Check
                  class={cn(
                    "h-2.5 w-2.5 stroke-[3] transition-opacity",
                    isOn ? "opacity-100" : "opacity-0",
                  )}
                />
              </span>
              <span class="font-mono">{opt.value}</span>
              {#if isPreset}
                <span class="rounded bg-violet-500/15 px-1 text-[9px] text-violet-600 dark:text-violet-300">
                  preset
                </span>
              {/if}
            </button>
          {/each}
        </div>
      {:else if field.type === "string_list"}
        <!-- Free-form removable tag pills + add input (commits on Enter / blur so regex {2,4} & globs {a,b} stay intact) -->
        {@const tags = Array.isArray(currentVal) ? (currentVal as string[]) : []}
        {#if tags.length > 0}
          <div class="flex flex-wrap gap-1">
            {#each tags as tag (tag)}
              <span class="inline-flex items-center gap-1 rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] text-foreground">
                {tag}
                <button
                  type="button"
                  onclick={() => removeListTag(field.key, tag)}
                  class="text-muted-foreground hover:text-destructive cursor-pointer"
                  aria-label={`Remove ${tag}`}
                >
                  <X class="h-2.5 w-2.5" />
                </button>
              </span>
            {/each}
          </div>
        {/if}
        <Input
          id={`f-${field.key}`}
          bind:value={
            () => listDrafts[field.key] ?? "",
            (v) => (listDrafts = { ...listDrafts, [field.key]: String(v ?? "") })
          }
          placeholder={field.placeholder ? `${field.placeholder} (Enter to add)` : "Add item (Enter)"}
          class="font-mono"
          onkeydown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              addListTag(field.key, listDrafts[field.key] ?? "");
            }
          }}
          onblur={() => {
            const pending = (listDrafts[field.key] ?? "").trim();
            if (pending) addListTag(field.key, pending);
          }}
        />
      {:else if field.type === "code"}
        <div class="space-y-1.5">
          <textarea
            id={`f-${field.key}`}
            rows={5}
            value={typeof currentVal === "string" ? currentVal : ""}
            placeholder={field.placeholder}
            oninput={(e) => setParam(field.key, e.currentTarget.value)}
            class="w-full rounded-md border border-input bg-background p-2 font-mono text-[11px] text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          ></textarea>
          <Button
            size="sm"
            variant="outline"
            class="w-full justify-center"
            onclick={() =>
              openScriptModal({
                title: `${itemId} — ${field.label}`,
                value: typeof currentVal === "string" ? currentVal : "",
                fieldKey: field.key,
              })}
          >
            <Code2 class="h-3.5 w-3.5" />
            Open Code Editor
          </Button>
        </div>
      {:else if field.secret}
        <div class="flex items-center gap-1.5">
          <Input
            id={`f-${field.key}`}
            type={revealedSecrets[field.key] ? "text" : "password"}
            value={typeof currentVal === "string" ? currentVal : ""}
            placeholder={field.placeholder}
            class="font-mono"
            oninput={(e) => setParam(field.key, e.currentTarget.value)}
          />
          <Button
            size="icon"
            variant="outline"
            onclick={() =>
              (revealedSecrets = {
                ...revealedSecrets,
                [field.key]: !revealedSecrets[field.key],
              })}
            title={revealedSecrets[field.key] ? "Hide value" : "Show value"}
          >
            {#if revealedSecrets[field.key]}
              <EyeOff class="h-3.5 w-3.5" />
            {:else}
              <Eye class="h-3.5 w-3.5" />
            {/if}
          </Button>
        </div>
      {:else if field.options}
        <!-- String with suggested presets (e.g. unpack.encoding) -->
        {@const strVal = typeof currentVal === "string" ? currentVal : ""}
        {@const effectiveVal = strVal || String(field.defaultValue ?? "")}
        {@const isCustom =
          Boolean(customInputFields[field.key]) ||
          !field.options.some((o) => o.value === effectiveVal)}
        <div class="space-y-1.5">
          <Select
            value={isCustom ? "__custom__" : effectiveVal}
            options={[...field.options, { value: "__custom__", label: "Custom value..." }]}
            onValueChange={(v) => {
              if (v === "__custom__") {
                customInputFields = { ...customInputFields, [field.key]: true };
              } else {
                customInputFields = { ...customInputFields, [field.key]: false };
                setParam(field.key, v === field.defaultValue ? undefined : v);
              }
            }}
          />
          {#if isCustom}
            <Input
              id={`f-${field.key}`}
              value={strVal}
              placeholder={field.placeholder}
              class="font-mono"
              oninput={(e) => {
                customInputFields = { ...customInputFields, [field.key]: true };
                setParam(field.key, e.currentTarget.value);
              }}
            />
          {/if}
        </div>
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

      <!-- Dedicated 3-mode Script Source selector for unpack_script -->
      {#if !isSink && nodeSpec?.kind === "unpack_script"}
        {@const presetField = meta.fields.find((f) => f.key === "preset")}
        {@const presetOptions = presetField?.options ?? []}
        <div class="space-y-2.5 rounded-lg border border-border bg-muted/20 p-2.5">
          <div class="flex items-center justify-between">
            <span class="text-[11px] font-medium text-muted-foreground">Script Source</span>
            <div class="inline-flex rounded-md border border-border bg-background p-0.5 text-[10.5px]">
              {#each [
                { id: "preset", label: "Preset" },
                { id: "inline", label: "Inline" },
                { id: "file", label: "File" },
              ] as tab (tab.id)}
                <button
                  type="button"
                  onclick={() => switchScriptMode(tab.id as ScriptSourceMode)}
                  class={cn(
                    "rounded px-2 py-0.5 font-medium transition-colors cursor-pointer",
                    scriptSourceMode === tab.id
                      ? "bg-primary text-primary-foreground"
                      : "text-muted-foreground hover:text-foreground",
                  )}
                >
                  {tab.label}
                </button>
              {/each}
            </div>
          </div>

          {#if scriptSourceMode === "preset"}
            <Select
              value={typeof targetParams.preset === "string" ? targetParams.preset : ""}
              options={presetOptions}
              placeholder="Choose a script preset..."
              onValueChange={(v) => setParam("preset", v)}
            />
            {#if activePresetInfo}
              <div class="space-y-1.5 rounded-md border border-border/70 bg-background/80 p-2 text-[11px]">
                <div class="flex items-center justify-between gap-2">
                  <span class="truncate font-medium text-foreground">{activePresetInfo.name}</span>
                  <Badge variant={activePresetInfo.origin === "user" ? "secondary" : "outline"} class="text-[9.5px]">
                    {activePresetInfo.origin}
                  </Badge>
                </div>
                {#if activePresetInfo.description}
                  <p class="text-[10.5px] leading-snug text-muted-foreground">
                    {activePresetInfo.description}
                  </p>
                {/if}
                <div class="flex flex-wrap gap-1.5 font-mono text-[10px] text-muted-foreground">
                  {#if activePresetInfo.suffixes.length > 0}
                    <span class="rounded bg-muted px-1.5 py-0.5">
                      suffix: {activePresetInfo.suffixes.join(", ")}
                    </span>
                  {/if}
                  {#if activePresetInfo.magics.length > 0}
                    <span class="rounded bg-muted px-1.5 py-0.5">
                      magic: {activePresetInfo.magics.join(", ")}
                    </span>
                  {/if}
                </div>
                <div class="flex items-center gap-1.5 pt-0.5">
                  <Button
                    size="sm"
                    variant="outline"
                    class="h-7 flex-1 justify-center text-[11px]"
                    onclick={() =>
                      openScriptModal({
                        title: `Preset: ${activePresetInfo.name}`,
                        subtitle: `${activePresetInfo.id} (${activePresetInfo.origin})`,
                        value: activePresetInfo.source,
                        readonly: true,
                        canFork: true,
                      })}
                  >
                    <Code2 class="h-3.5 w-3.5" />
                    Inspect / Fork
                  </Button>
                  {#if activePresetInfo.origin === "user"}
                    <Button
                      size="icon"
                      variant="ghost"
                      class="h-7 w-7 text-muted-foreground hover:text-destructive"
                      onclick={() => deleteSelectedUserPreset(activePresetInfo.id)}
                      title={`Delete user preset '${activePresetInfo.id}'`}
                    >
                      <Trash2 class="h-3.5 w-3.5" />
                    </Button>
                  {/if}
                </div>
              </div>
            {/if}
          {:else if scriptSourceMode === "inline"}
            {@const inlineSrc = typeof targetParams.script === "string" ? targetParams.script : ""}
            <pre class="max-h-28 overflow-hidden rounded-md border border-border bg-background p-2 font-mono text-[10.5px] leading-relaxed text-foreground/85">{inlineSrc || "// Empty script"}</pre>
            <Button
              size="sm"
              variant="default"
              class="w-full justify-center"
              onclick={() =>
                openScriptModal({
                  title: `Edit Script — ${itemId}`,
                  subtitle: typeof targetParams.suffix === "string" ? `Target suffix: ${targetParams.suffix}` : "Rhai TOC extractor",
                  value: inlineSrc,
                  readonly: false,
                  fieldKey: "script",
                })}
            >
              <Code2 class="h-3.5 w-3.5" />
              Open Code Editor &amp; API Help
            </Button>
          {:else}
            <div class="space-y-1.5">
              <Input
                value={typeof targetParams.script_file === "string" ? targetParams.script_file : ""}
                placeholder="scripts/unpack.rhai"
                class="font-mono"
                oninput={(e) => {
                  const nextVal = e.currentTarget.value;
                  mutateTargetParams((params) => {
                    params.script_file = nextVal;
                  });
                }}
              />
              <Button
                size="sm"
                variant="outline"
                class="w-full justify-center"
                onclick={() =>
                  openScriptModal({
                    title: "Rhai Script API Reference",
                    subtitle: "Read-only API guide & example skeleton",
                    value: '// Rhai TOC extractor script\n// r.assert_magic("MPAK");\n// emit_slice("entry.bin", 0, archive_size);\n',
                    readonly: true,
                    canFork: false,
                  })}
              >
                <BookOpen class="h-3.5 w-3.5" />
                View Rhai API Reference
              </Button>
            </div>
          {/if}
        </div>
      {/if}

      <!-- Basic Parameters -->
      {#each basicFields as field (field.key)}
        {@render renderField(field)}
      {/each}

      <!-- Per-Format Options (shown for selected formats declaring custom params, e.g. unity_assets) -->
      {#if activeFormatsWithOptions.length > 0}
        <div class="space-y-2.5 rounded-lg border border-border/80 bg-muted/20 p-2.5">
          {#each activeFormatsWithOptions as fmt (fmt.id)}
            <div class="space-y-2">
              <div class="flex items-center justify-between gap-2">
                <span class="font-mono text-[10.5px] font-semibold text-foreground">
                  {fmt.id}
                </span>
                <span class="text-[10px] text-muted-foreground">Format options</span>
              </div>
              {#each fmt.params ?? [] as p (p.key)}
                {@const val = getFormatOptionValue(fmt.id, p.key, p.default)}
                <div class="space-y-1">
                  <label
                    for={`fo-${fmt.id}-${p.key}`}
                    class="text-[11px] font-medium text-muted-foreground"
                  >
                    {p.label}
                  </label>
                  {#if p.options && p.options.length > 0}
                    <Select
                      value={val}
                      options={p.options}
                      onValueChange={(next) =>
                        setFormatOptionValue(fmt.id, p.key, next, p.default)}
                    />
                  {:else}
                    <Input
                      id={`fo-${fmt.id}-${p.key}`}
                      value={val}
                      placeholder={p.placeholder}
                      class="font-mono"
                      oninput={(e) =>
                        setFormatOptionValue(fmt.id, p.key, e.currentTarget.value, p.default)}
                    />
                  {/if}
                  {#if p.description}
                    <p class="text-[10px] text-muted-foreground">{p.description}</p>
                  {/if}
                </div>
              {/each}
            </div>
          {/each}
        </div>
      {/if}

      <!-- WASM Plugin Options (dynamically rendered from the plugin's "anymount.descriptor" custom section) -->
      {#if activeWasmPlugin}
        <div class="space-y-2.5 rounded-lg border border-border/80 bg-muted/20 p-2.5">
          <div class="flex items-center justify-between gap-2">
            <span class="font-mono text-[10.5px] font-semibold text-foreground">
              {activeWasmPlugin.id}
            </span>
            <span class="text-[10px] text-muted-foreground">Plugin options</span>
          </div>
          {#snippet renderPluginParam(p: ParamDescriptor)}
            {@const val = getPluginParamValue(p)}
            <div class="space-y-1">
              {#if p.kind === "boolean"}
                <div class="flex items-center justify-between gap-2 py-0.5">
                  <label for={`wp-${p.key}`} class="text-[11px] font-medium text-muted-foreground">
                    {p.label}
                  </label>
                  <Switch
                    checked={Boolean(val)}
                    onCheckedChange={(checked) => setPluginParamValue(p, checked)}
                  />
                </div>
              {:else}
                <label for={`wp-${p.key}`} class="text-[11px] font-medium text-muted-foreground">
                  {p.label}
                </label>
                {#if p.kind === "enum" && p.options && p.options.length > 0}
                  <Select
                    value={typeof val === "string" ? val : ""}
                    options={p.options}
                    onValueChange={(next) => setPluginParamValue(p, next)}
                  />
                {:else if p.kind === "string_list"}
                  <Input
                    id={`wp-${p.key}`}
                    value={Array.isArray(val) ? val.join(", ") : typeof val === "string" ? val : ""}
                    placeholder={p.placeholder}
                    class="font-mono"
                    oninput={(e) => {
                      const items = e.currentTarget.value
                        .split(",")
                        .map((s) => s.trim())
                        .filter(Boolean);
                      setPluginParamValue(p, items);
                    }}
                  />
                {:else if p.secret}
                  {@const secretKey = `wp:${p.key}`}
                  {@const revealed = Boolean(revealedSecrets[secretKey])}
                  <div class="relative flex items-center">
                    <Input
                      id={`wp-${p.key}`}
                      type={revealed ? "text" : "password"}
                      value={val !== undefined && val !== null ? String(val) : ""}
                      placeholder={p.placeholder}
                      class="pr-8 font-mono"
                      oninput={(e) => setPluginParamValue(p, e.currentTarget.value.trim())}
                    />
                    <button
                      type="button"
                      onclick={() =>
                        (revealedSecrets = { ...revealedSecrets, [secretKey]: !revealed })}
                      class="absolute right-2 text-muted-foreground hover:text-foreground cursor-pointer"
                      title={revealed ? "Hide value" : "Show value"}
                    >
                      {#if revealed}
                        <EyeOff class="h-3.5 w-3.5" />
                      {:else}
                        <Eye class="h-3.5 w-3.5" />
                      {/if}
                    </button>
                  </div>
                {:else}
                  <Input
                    id={`wp-${p.key}`}
                    type={p.kind === "integer" ? "number" : "text"}
                    value={val !== undefined && val !== null ? String(val) : ""}
                    placeholder={p.placeholder}
                    class="font-mono"
                    oninput={(e) => {
                      const raw = e.currentTarget.value.trim();
                      if (!raw) {
                        setPluginParamValue(p, undefined);
                      } else if (p.kind === "integer") {
                        const n = Number(raw);
                        setPluginParamValue(p, Number.isFinite(n) ? Math.trunc(n) : raw);
                      } else {
                        setPluginParamValue(p, raw);
                      }
                    }}
                  />
                {/if}
              {/if}
              {#if p.description}
                <p class="text-[10px] text-muted-foreground">{p.description}</p>
              {/if}
            </div>
          {/snippet}

          {#each activeWasmBasicParams as p (p.key)}
            {@render renderPluginParam(p)}
          {/each}

          {#if activeWasmAdvancedParams.length > 0}
            <div class="border-t border-border/60 pt-1.5">
              <button
                type="button"
                onclick={() => (pluginAdvancedOpen = !pluginAdvancedOpen)}
                class="flex w-full items-center gap-1 text-left text-[10.5px] font-medium text-muted-foreground hover:text-foreground cursor-pointer"
              >
                {#if pluginAdvancedOpen}
                  <ChevronDown class="h-3 w-3" />
                {:else}
                  <ChevronRight class="h-3 w-3" />
                {/if}
                More plugin options ({activeWasmAdvancedParams.length})
              </button>
              {#if pluginAdvancedOpen}
                <div class="mt-2 space-y-2">
                  {#each activeWasmAdvancedParams as p (p.key)}
                    {@render renderPluginParam(p)}
                  {/each}
                </div>
              {/if}
            </div>
          {/if}
        </div>
      {/if}

      <!-- Path Rules Editor (unpack / xor / wasm / mux_mkv) -->
      {#if !isSink && (nodeSpec?.kind === "unpack" || nodeSpec?.kind === "xor" || nodeSpec?.kind === "wasm" || nodeSpec?.kind === "mux_mkv")}
        {#key `${graphName}::${subgraphId ?? ""}::${selectedFlowId}`}
          {@const currentRules = Array.isArray(targetParams.rules)
            ? (targetParams.rules as Record<string, unknown>[])
            : []}
          <PathRulesEditor
            kind={nodeSpec.kind}
            rules={currentRules}
            {archiveFormats}
            {wasmPlugins}
            defaultWasmPluginId={typeof targetParams.plugin === "string" ? targetParams.plugin : ""}
            onChange={(nextRules) => setParam("rules", nextRules)}
          />
        {/key}
      {/if}

      <!-- Collapsible Advanced Parameters -->
      {#if advancedFields.length > 0}
        <div class="rounded-lg border border-border/80 bg-muted/15">
          <button
            type="button"
            onclick={() => (advancedOpen = !advancedOpen)}
            class="flex w-full items-center justify-between gap-2 px-2.5 py-2 text-left text-[11px] font-medium text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
          >
            <span class="inline-flex items-center gap-1.5">
              {#if advancedOpen}
                <ChevronDown class="h-3.5 w-3.5" />
              {:else}
                <ChevronRight class="h-3.5 w-3.5" />
              {/if}
              Advanced ({advancedFields.length})
            </span>
            {#if advancedCustomizedCount > 0}
              <Badge variant="secondary" class="px-1.5 py-0 text-[9.5px]">
                {advancedCustomizedCount} set
              </Badge>
            {/if}
          </button>
          {#if advancedOpen}
            <div class="space-y-3 border-t border-border/70 px-2.5 py-2.5">
              {#each advancedFields as field (field.key)}
                {@render renderField(field)}
              {/each}
            </div>
          {/if}
        </div>
      {/if}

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

  <ScriptEditorDialog
    bind:open={scriptModalOpen}
    title={scriptModalTitle}
    subtitle={scriptModalSubtitle}
    value={scriptModalValue}
    readonly={scriptModalReadonly}
    {dark}
    apiReference={scriptsInfo?.api_reference ?? ""}
    scriptsDir={scriptsInfo?.scripts_dir ?? ""}
    defaultSuffix={typeof targetParams.suffix === "string" ? targetParams.suffix : ""}
    onApply={(next) => {
      if (nodeSpec?.kind === "unpack_script" && scriptModalFieldKey === "script") {
        mutateTargetParams((params) => {
          params.script = next;
        });
      } else {
        setParam(scriptModalFieldKey, next);
      }
    }}
    onFork={scriptModalCanFork ? forkPresetToInline : undefined}
    onPresetSaved={async (savedId) => {
      await refreshScriptsInfo(true);
      if (nodeSpec?.kind === "unpack_script") {
        mutateTargetParams((params) => {
          delete params.script;
          delete params.script_file;
          params.preset = savedId;
        });
      }
    }}
  />
{/if}
