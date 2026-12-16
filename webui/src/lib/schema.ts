import { SvelteMap } from "svelte/reactivity";
import { formatBytes } from "./utils";
import type {
  ArchiveFormatInfo,
  GraphDoc,
  NodeDescriptor,
  NodeMetric,
  NodePos,
  ParamDescriptor,
  ParamKind,
  RawNodeSpec,
  RawSinkSpec,
  SchemaResponse,
  SinkDescriptor,
  SinkRuntime,
  SubgraphDef,
  WasmPluginInfo,
} from "./api";

type NodeCategory = "source" | "operator" | "sink" | "subgraph";
export type PortModel = "none" | "single" | "overlay" | "combine" | "sink" | "subgraph";

export interface PendingLink {
  nodeId: string;
  handleId: string | null;
  handleType: "source" | "target";
}

export interface GraphIssue {
  id: string;
  severity: "error" | "warning";
  scope: "root" | "subgraph" | "toml" | "runtime";
  subgraphId?: string;
  flowId?: string;
  targetId?: string;
  kind?: string;
  message: string;
}

type FieldType =
  | "text"
  | "number"
  | "boolean"
  | "select"
  | "string_list"
  | "code";

export interface FieldSpec {
  key: string;
  label: string;
  type: FieldType;
  advanced?: boolean;
  secret?: boolean;
  placeholder?: string;
  hint?: string;
  defaultValue?: unknown;
  options?: { value: string; label: string }[];
}

export interface NodeTypeMeta {
  kind: string;
  label: string;
  category: NodeCategory;
  portModel: PortModel;
  description: string;
  platformOnly?: "windows" | "linux";
  defaults: Record<string, unknown>;
  fields: FieldSpec[];
}

/**
 * Interactive canvas starter overrides applied on top of Rust's `ParamDescriptor` defaults
 * ONLY where canvas UX differs from serde defaults (e.g. WebDAV uses `:0` ephemeral port;
 * required fields get valid starters so newly dropped nodes are immediately usable).
 */
const STARTER_OVERRIDES: Record<string, Record<string, unknown>> = {
  local: { path: "." },
  memfs: { quota: "64 MiB" },
  unpack_script: { preset: "cri_afs2" },
  filter: { ignore_os_junk: true },
  xor: { key_hex: "ff" },
  sub_tree: { prefix: "/" },
  webdav: { listen: "127.0.0.1:0" },
};

function mapParamKind(kind: ParamKind): FieldType {
  switch (kind) {
    case "integer":
      return "number";
    case "boolean":
      return "boolean";
    case "enum":
      return "select";
    case "string_list":
      return "string_list";
    case "code":
      return "code";
    case "string":
    case "byte_size":
    case "duration":
    default:
      return "text";
  }
}

function toFieldSpec(p: ParamDescriptor): FieldSpec {
  return {
    key: p.key,
    label: p.label,
    type: mapParamKind(p.kind),
    advanced: p.advanced,
    secret: p.secret,
    placeholder: p.placeholder,
    hint: p.description,
    defaultValue: p.default,
    options: p.options && p.options.length > 0 ? p.options : undefined,
  };
}

function deriveDefaults(kind: string, portModel: PortModel, params: ParamDescriptor[]): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (portModel === "overlay") out.layers = [];
  if (portModel === "combine") out.mounts = {};
  for (const p of params) {
    if (p.default !== undefined) {
      out[p.key] = p.default;
    } else if (p.required && p.placeholder) {
      out[p.key] = p.placeholder;
    }
  }
  const overrides = STARTER_OVERRIDES[kind];
  return overrides ? { ...out, ...structuredClone(overrides) } : out;
}

function fromNodeDescriptor(desc: NodeDescriptor): NodeTypeMeta {
  return {
    kind: desc.kind,
    label: desc.label,
    category: desc.category,
    portModel: desc.port_model,
    description: desc.description,
    defaults: deriveDefaults(desc.kind, desc.port_model, desc.params),
    fields: desc.params.map(toFieldSpec),
  };
}

function fromSinkDescriptor(desc: SinkDescriptor): NodeTypeMeta {
  return {
    kind: desc.kind,
    label: desc.label,
    category: "sink",
    portModel: "sink",
    description: desc.description,
    platformOnly: desc.platform_only,
    defaults: deriveDefaults(desc.kind, "sink", desc.params),
    fields: desc.params.map(toFieldSpec),
  };
}

/** Reactive registry hydrated directly from Rust's `GET /api/v1/schema` (single source of truth). */
const NODE_META_MAP = new SvelteMap<string, NodeTypeMeta>();
const ARCHIVE_FORMAT_MAP = new SvelteMap<string, ArchiveFormatInfo>();
const WASM_PLUGIN_MAP = new SvelteMap<string, WasmPluginInfo>();
const SCHEMA_META = new SvelteMap<string, number>();
let lastSchemaJson = "";

export function getSchemaRevision(): number {
  return SCHEMA_META.get("rev") ?? 0;
}

export function applyBackendSchema(schema: SchemaResponse): void {
  const serialized = JSON.stringify(schema);
  if (serialized === lastSchemaJson) return;
  lastSchemaJson = serialized;

  NODE_META_MAP.clear();
  for (const n of schema.nodes) {
    NODE_META_MAP.set(n.kind, fromNodeDescriptor(n));
  }
  for (const s of schema.sinks) {
    NODE_META_MAP.set(s.kind, fromSinkDescriptor(s));
  }
  ARCHIVE_FORMAT_MAP.clear();
  for (const f of schema.archive_formats) {
    ARCHIVE_FORMAT_MAP.set(f.id, f);
  }
  WASM_PLUGIN_MAP.clear();
  for (const p of schema.wasm_plugins ?? []) {
    WASM_PLUGIN_MAP.set(p.id, p);
  }
  SCHEMA_META.set("rev", (SCHEMA_META.get("rev") ?? 0) + 1);
}

export function getArchiveFormats(): ArchiveFormatInfo[] {
  return Array.from(ARCHIVE_FORMAT_MAP.values());
}

export function getWasmPlugins(): WasmPluginInfo[] {
  return Array.from(WASM_PLUGIN_MAP.values());
}

export function getNodeCatalog(): NodeTypeMeta[] {
  return Array.from(NODE_META_MAP.values());
}

export function formatMetricValue(m: NodeMetric): string {
  if (m.unit === "bytes" && typeof m.value === "number") {
    return formatBytes(m.value);
  }
  if (m.unit === "percent" && typeof m.value === "number") {
    return `${m.value.toFixed(1)}%`;
  }
  if (m.unit === "bool" && typeof m.value === "boolean") {
    return m.value ? "Yes" : "No";
  }
  if (m.unit === "count" && typeof m.value === "number") {
    return m.value.toLocaleString();
  }
  return String(m.value);
}

export function getNodeMeta(kind: string): NodeTypeMeta {
  if (kind === "subgraph") {
    return {
      kind: "subgraph",
      label: "Subgraph",
      category: "subgraph",
      portModel: "subgraph",
      description: "Self-contained reusable subgraph macro.",
      defaults: { subgraph: "", inputs: {}, params: {} },
      fields: [],
    };
  }
  return (
    NODE_META_MAP.get(kind) ?? {
      kind,
      label: kind,
      category: "operator",
      portModel: "single",
      description: "Custom plugin node.",
      defaults: {},
      fields: [],
    }
  );
}

export function isKindAvailable(
  meta: NodeTypeMeta,
  platform: string | undefined,
  nodeKinds: string[],
  sinkKinds: string[],
): { available: boolean; reason?: string } {
  if (meta.category === "subgraph") return { available: true };
  if (meta.category === "sink") {
    if (meta.platformOnly && platform && meta.platformOnly !== platform) {
      return {
        available: false,
        reason: meta.platformOnly === "windows" ? "Windows only" : "Linux only",
      };
    }
    if (sinkKinds.length > 0 && !sinkKinds.includes(meta.kind)) {
      return { available: false, reason: "Feature disabled" };
    }
    return { available: true };
  }
  if (nodeKinds.length > 0 && !nodeKinds.includes(meta.kind)) {
    return { available: false, reason: "Feature disabled" };
  }
  return { available: true };
}

/** Concise human-readable summary shown inside a Canvas node card (zero internal jargon). */
export function summarizeNodeParams(spec: RawNodeSpec): string {
  const p = spec.params;
  switch (spec.kind) {
    case "local": {
      const raw = String(p.path ?? "").trim();
      if (!raw) return "No path set";
      if (raw === ".") return "./ (cwd)";
      return raw;
    }
    case "memfs":
      return p.quota ? `Quota ${p.quota}` : "Unlimited RAM";
    case "block_cache":
      return p.budget ? `Budget ${p.budget}` : "Default cache";
    case "meta_cache":
      return p.ttl ? `TTL ${p.ttl}` : "TTL 5s";
    case "unpack": {
      if (Array.isArray(p.formats) && p.formats.length > 0) {
        return (p.formats as string[]).join(", ");
      }
      const defaults = Array.from(ARCHIVE_FORMAT_MAP.values())
        .filter((f) => f.default_enabled !== false)
        .map((f) => f.id);
      return defaults.length > 0
        ? `Built-in (${defaults.join(", ")})`
        : "Built-in defaults";
    }
    case "unpack_script": {
      if (typeof p.preset === "string" && p.preset) {
        return p.suffix ? `preset:${p.preset} (*${p.suffix})` : `preset:${p.preset}`;
      }
      if (typeof p.script_file === "string" && p.script_file) {
        return p.suffix ? `*${p.suffix} (${p.script_file})` : p.script_file;
      }
      return p.suffix ? `*${p.suffix}` : "Custom script";
    }
    case "wasm": {
      if (typeof p.plugin === "string" && p.plugin) {
        return p.keep_original ? `wasm:${p.plugin} (+orig)` : `wasm:${p.plugin}`;
      }
      if (typeof p.plugin_file === "string" && p.plugin_file) {
        return p.plugin_file;
      }
      return "WASM transcode";
    }
    case "overlay": {
      const n = Array.isArray(p.layers) ? p.layers.length : 0;
      const up = typeof p.upper === "string" && p.upper ? " + upper" : "";
      return `${n} layer${n === 1 ? "" : "s"}${up}`;
    }
    case "combine": {
      const m = p.mounts && typeof p.mounts === "object" ? Object.keys(p.mounts as object).length : 0;
      return `${m} mounted path${m === 1 ? "" : "s"}`;
    }
    case "filter": {
      const countArr = (v: unknown) => (Array.isArray(v) ? v.length : 0);
      const inc = countArr(p.include_globs) + countArr(p.include_regex);
      const exc =
        countArr(p.exclude_names) +
        countArr(p.exclude_suffixes) +
        countArr(p.exclude_globs) +
        countArr(p.exclude_regex);
      const parts: string[] = [];
      if (inc > 0) parts.push(`${inc} include`);
      if (exc > 0) parts.push(`${exc} exclude`);
      if (parts.length > 0) return parts.join(" · ");
      return p.ignore_os_junk ? "Hide OS junk" : "Pass through";
    }
    case "xor":
      return p.suffix ? `XOR (*${p.suffix})` : "XOR all files";
    case "sub_tree":
      return String(p.prefix ?? "/");
    case "sub_range":
      return p.len != null ? `offset ${p.offset ?? 0}, len ${p.len}` : `offset ${p.offset ?? 0}`;
    case "name_sanitizer":
      return `${p.profile ?? "windows"} · ${p.mode ?? "fullwidth"}`;
    case "read_only":
      return "Read-only";
    case "subgraph": {
      const sg = String(p.subgraph ?? "");
      return sg ? `Subgraph · ${sg}` : "Unbound subgraph";
    }
    default:
      return spec.kind;
  }
}

export function summarizeSinkParams(spec: RawSinkSpec): string {
  const p = spec.params;
  if (spec.kind === "webdav") return String(p.listen ?? "127.0.0.1:8080");
  if (spec.kind === "dokany") return String(p.mountpoint ?? "auto");
  if (spec.kind === "fuse") return String(p.mountpoint ?? "/mnt/anymount");
  return spec.kind;
}

/** Extracts all upstream node references of a node (including `type = "subgraph"` port bindings). */
export function getNodeInputs(spec: RawNodeSpec): { target: string; handle: string; label?: string }[] {
  const meta = getNodeMeta(spec.kind);
  const p = spec.params;
  if (meta.portModel === "none") return [];
  if (meta.portModel === "subgraph") {
    const out: { target: string; handle: string; label?: string }[] = [];
    if (p.inputs && typeof p.inputs === "object") {
      for (const [port, target] of Object.entries(p.inputs as Record<string, unknown>)) {
        if (typeof target === "string" && target) {
          out.push({ target, handle: `port:${port}`, label: port });
        }
      }
    }
    return out;
  }
  if (meta.portModel === "overlay") {
    const out: { target: string; handle: string; label?: string }[] = [];
    if (Array.isArray(p.layers)) {
      (p.layers as unknown[]).forEach((item, idx) => {
        if (typeof item === "string" && item) {
          out.push({ target: item, handle: "layers", label: `#${idx + 1}` });
        }
      });
    }
    if (typeof p.upper === "string" && p.upper) {
      out.push({ target: p.upper, handle: "upper", label: "upper" });
    }
    return out;
  }
  if (meta.portModel === "combine") {
    const out: { target: string; handle: string; label?: string }[] = [];
    if (p.mounts && typeof p.mounts === "object") {
      for (const [prefix, target] of Object.entries(p.mounts as Record<string, unknown>)) {
        if (typeof target === "string" && target) {
          out.push({ target, handle: "mounts", label: prefix });
        }
      }
    }
    return out;
  }
  if (typeof p.input === "string" && p.input) {
    return [{ target: p.input, handle: "input" }];
  }
  return [];
}

/** Layered left-to-right DAG layout for root graph or any subgraph definition. */
function autoLayoutNodes(
  nodeMap: Record<string, RawNodeSpec>,
  sinkIds: string[],
  options?: { includeSubgraphBoundaries?: boolean },
): Record<string, NodePos> {
  const nodeIds = Object.keys(nodeMap);
  const depth = new Map<string, number>();
  const visiting = new Set<string>();

  function calcDepth(id: string): number {
    if (depth.has(id)) return depth.get(id)!;
    if (visiting.has(id)) return 0;
    visiting.add(id);
    const spec = nodeMap[id];
    let d = 0;
    if (spec) {
      for (const inp of getNodeInputs(spec)) {
        if (nodeMap[inp.target]) {
          d = Math.max(d, calcDepth(inp.target) + 1);
        }
      }
    }
    visiting.delete(id);
    depth.set(id, d);
    return d;
  }

  let maxNodeDepth = 0;
  for (const id of nodeIds) {
    maxNodeDepth = Math.max(maxNodeDepth, calcDepth(id));
  }

  const colOffset = options?.includeSubgraphBoundaries ? 1 : 0;
  const columns = new Map<number, string[]>();
  if (options?.includeSubgraphBoundaries) {
    columns.set(0, ["sg:inputs"]);
  }
  for (const id of nodeIds) {
    const col = (depth.get(id) ?? 0) + colOffset;
    const list = columns.get(col) ?? [];
    list.push(id);
    columns.set(col, list);
  }
  if (options?.includeSubgraphBoundaries) {
    const outCol = nodeIds.length > 0 ? maxNodeDepth + colOffset + 1 : 1;
    columns.set(outCol, ["sg:output"]);
  } else if (sinkIds.length > 0) {
    const sinkCol = nodeIds.length > 0 ? maxNodeDepth + 1 : 0;
    columns.set(sinkCol, sinkIds.map((s) => `sink:${s}`));
  }

  const X_GAP = 280;
  const Y_GAP = 148;
  const positions: Record<string, NodePos> = {};

  for (const [col, items] of [...columns.entries()].sort((a, b) => a[0] - b[0])) {
    const totalH = (items.length - 1) * Y_GAP;
    const startY = Math.max(40, 220 - totalH / 2);
    items.forEach((key, idx) => {
      positions[key] = {
        x: Math.round(60 + col * X_GAP),
        y: Math.round(startY + idx * Y_GAP),
      };
    });
  }

  return positions;
}

export function autoLayoutDoc(doc: GraphDoc): Record<string, NodePos> {
  return autoLayoutNodes(doc.nodes, Object.keys(doc.sinks));
}

export function autoLayoutSubgraph(def: SubgraphDef): Record<string, NodePos> {
  return autoLayoutNodes(def.nodes, [], { includeSubgraphBoundaries: true });
}

export function wouldCreateCycleInNodes(
  nodeMap: Record<string, RawNodeSpec>,
  sourceId: string,
  targetId: string,
): boolean {
  if (sourceId === targetId) return true;
  if (sourceId.startsWith("$") || sourceId === "sg:inputs") return false;
  const stack = [sourceId];
  const seen = new Set<string>();
  while (stack.length > 0) {
    const cur = stack.pop()!;
    if (cur === targetId) return true;
    if (seen.has(cur)) continue;
    seen.add(cur);
    const spec = nodeMap[cur];
    if (!spec) continue;
    for (const inp of getNodeInputs(spec)) {
      stack.push(inp.target);
    }
  }
  return false;
}

export function generateUniqueId(base: string, existing: Record<string, unknown>): string {
  const clean = base.replace(/[^a-zA-Z0-9_-]/g, "_");
  if (!(clean in existing)) return clean;
  for (let i = 2; i < 999; i++) {
    const candidate = `${clean}_${i}`;
    if (!(candidate in existing)) return candidate;
  }
  return `${clean}_${Date.now()}`;
}

export function cloneDoc(doc: GraphDoc): GraphDoc {
  const cloned = JSON.parse(JSON.stringify(doc)) as GraphDoc;
  if (!cloned.subgraphs) cloned.subgraphs = {};
  return cloned;
}

function getScopeNodes(doc: GraphDoc, subgraphId: string | null): Record<string, RawNodeSpec> {
  if (subgraphId) {
    return doc.subgraphs[subgraphId]?.nodes ?? {};
  }
  return doc.nodes;
}

function getScopeUi(doc: GraphDoc, subgraphId: string | null): Record<string, NodePos> {
  if (subgraphId) {
    return doc.subgraphs[subgraphId]?.ui ?? {};
  }
  return doc.ui;
}

/** Connects an edge inside either the root graph (`subgraphId = null`) or a subgraph definition. */
export function connectEdgeInScope(
  doc: GraphDoc,
  subgraphId: string | null,
  sourceFlowId: string,
  sourceHandle: string | null | undefined,
  targetFlowId: string,
  targetHandle: string | null | undefined,
): GraphDoc {
  const next = cloneDoc(doc);

  // Inside a subgraph, dragging from virtual `sg:inputs` port handle binds `$<port>`.
  const resolvedSource =
    subgraphId && sourceFlowId === "sg:inputs" && sourceHandle?.startsWith("in:")
      ? `$${sourceHandle.slice(3)}`
      : sourceFlowId;

  // Inside a subgraph, dragging into virtual `sg:output` updates `def.output`.
  if (subgraphId && targetFlowId === "sg:output") {
    if (!resolvedSource.startsWith("$") && next.subgraphs[subgraphId]?.nodes[resolvedSource]) {
      next.subgraphs[subgraphId].output = resolvedSource;
    }
    return next;
  }

  if (!subgraphId && targetFlowId.startsWith("sink:")) {
    const sinkId = targetFlowId.slice(5);
    if (next.sinks[sinkId]) {
      next.sinks[sinkId].root = resolvedSource;
    }
    return next;
  }

  const nodeMap = getScopeNodes(next, subgraphId);
  const node = nodeMap[targetFlowId];
  if (!node) return next;
  const meta = getNodeMeta(node.kind);

  if (meta.portModel === "subgraph") {
    const port = targetHandle?.startsWith("port:") ? targetHandle.slice(5) : "";
    if (port) {
      const inputs: Record<string, string> =
        node.params.inputs && typeof node.params.inputs === "object"
          ? { ...(node.params.inputs as Record<string, string>) }
          : {};
      inputs[port] = resolvedSource;
      node.params.inputs = inputs;
    }
  } else if (meta.portModel === "overlay") {
    if (targetHandle === "upper") {
      node.params.upper = resolvedSource;
    } else {
      const layers = Array.isArray(node.params.layers)
        ? [...(node.params.layers as string[])]
        : [];
      if (!layers.includes(resolvedSource)) {
        layers.push(resolvedSource);
      }
      node.params.layers = layers;
    }
  } else if (meta.portModel === "combine") {
    const mounts: Record<string, string> =
      node.params.mounts && typeof node.params.mounts === "object"
        ? { ...(node.params.mounts as Record<string, string>) }
        : {};
    const baseSeg = resolvedSource.replace(/^\$/, "");
    let prefix = `/${baseSeg}`;
    let n = 2;
    while (prefix in mounts) {
      prefix = `/${baseSeg}_${n++}`;
    }
    mounts[prefix] = resolvedSource;
    node.params.mounts = mounts;
  } else if (meta.portModel === "single") {
    node.params.input = resolvedSource;
  }
  return next;
}

/** Disconnects an edge inside either the root graph or a subgraph definition. */
export function disconnectEdgeInScope(
  doc: GraphDoc,
  subgraphId: string | null,
  sourceFlowId: string,
  sourceHandle: string | null | undefined,
  targetFlowId: string,
  targetHandle: string | null | undefined,
  label?: string,
): GraphDoc {
  const next = cloneDoc(doc);
  const resolvedSource =
    subgraphId && sourceFlowId === "sg:inputs" && sourceHandle?.startsWith("in:")
      ? `$${sourceHandle.slice(3)}`
      : sourceFlowId;

  if (subgraphId && targetFlowId === "sg:output") {
    if (next.subgraphs[subgraphId]?.output === resolvedSource) {
      next.subgraphs[subgraphId].output = "";
    }
    return next;
  }

  if (!subgraphId && targetFlowId.startsWith("sink:")) {
    const sinkId = targetFlowId.slice(5);
    if (next.sinks[sinkId] && next.sinks[sinkId].root === resolvedSource) {
      next.sinks[sinkId].root = "";
    }
    return next;
  }

  const nodeMap = getScopeNodes(next, subgraphId);
  const node = nodeMap[targetFlowId];
  if (!node) return next;
  const meta = getNodeMeta(node.kind);

  if (meta.portModel === "subgraph") {
    const port = targetHandle?.startsWith("port:") ? targetHandle.slice(5) : label ?? "";
    if (port && node.params.inputs && typeof node.params.inputs === "object") {
      const inputs = { ...(node.params.inputs as Record<string, string>) };
      if (inputs[port] === resolvedSource) {
        delete inputs[port];
      }
      node.params.inputs = inputs;
    }
  } else if (meta.portModel === "overlay") {
    if (targetHandle === "upper") {
      delete node.params.upper;
    } else if (Array.isArray(node.params.layers)) {
      node.params.layers = (node.params.layers as string[]).filter((x) => x !== resolvedSource);
    }
  } else if (meta.portModel === "combine") {
    if (node.params.mounts && typeof node.params.mounts === "object") {
      const mounts = { ...(node.params.mounts as Record<string, string>) };
      if (label && mounts[label] === resolvedSource) {
        delete mounts[label];
      } else {
        for (const [k, v] of Object.entries(mounts)) {
          if (v === resolvedSource) {
            delete mounts[k];
            break;
          }
        }
      }
      node.params.mounts = mounts;
    }
  } else if (node.params.input === resolvedSource) {
    delete node.params.input;
  }
  return next;
}

function replaceRefsInNode(spec: RawNodeSpec, replacer: (id: string) => string | undefined) {
  if (spec.kind === "subgraph") {
    if (spec.params.inputs && typeof spec.params.inputs === "object") {
      const inputs = spec.params.inputs as Record<string, unknown>;
      for (const k of Object.keys(inputs)) {
        if (typeof inputs[k] === "string") {
          const nextVal = replacer(inputs[k] as string);
          if (nextVal === undefined) delete inputs[k];
          else inputs[k] = nextVal;
        }
      }
    }
    return;
  }
  for (const key of ["input", "upper"]) {
    if (typeof spec.params[key] === "string") {
      const nextVal = replacer(spec.params[key] as string);
      if (nextVal === undefined) delete spec.params[key];
      else spec.params[key] = nextVal;
    }
  }
  if (Array.isArray(spec.params.layers)) {
    spec.params.layers = (spec.params.layers as unknown[])
      .map((v) => (typeof v === "string" ? replacer(v) : v))
      .filter((v): v is string => typeof v === "string" && v.length > 0);
  }
  if (spec.params.mounts && typeof spec.params.mounts === "object") {
    const m = spec.params.mounts as Record<string, unknown>;
    for (const k of Object.keys(m)) {
      if (typeof m[k] === "string") {
        const nextVal = replacer(m[k] as string);
        if (nextVal === undefined) delete m[k];
        else m[k] = nextVal;
      }
    }
  }
}

export function renameNodeInScope(
  doc: GraphDoc,
  subgraphId: string | null,
  oldId: string,
  newId: string,
): GraphDoc {
  const clean = newId.trim();
  const curNodes = getScopeNodes(doc, subgraphId);
  if (!clean || clean === oldId || !curNodes[oldId] || curNodes[clean]) return doc;

  const next = cloneDoc(doc);
  const nodeMap = getScopeNodes(next, subgraphId);
  const uiMap = getScopeUi(next, subgraphId);

  nodeMap[clean] = nodeMap[oldId];
  delete nodeMap[oldId];

  if (uiMap[oldId]) {
    uiMap[clean] = uiMap[oldId];
    delete uiMap[oldId];
  }

  for (const spec of Object.values(nodeMap)) {
    replaceRefsInNode(spec, (v) => (v === oldId ? clean : v));
  }

  if (subgraphId) {
    const def = next.subgraphs[subgraphId];
    if (def.output === oldId) def.output = clean;
    for (const ps of Object.values(def.params)) {
      if (ps.target.startsWith(`${oldId}.`)) {
        ps.target = `${clean}.${ps.target.slice(oldId.length + 1)}`;
      }
    }
  } else {
    for (const sink of Object.values(next.sinks)) {
      if (sink.root === oldId) sink.root = clean;
    }
  }
  return next;
}

export function renameSinkInDoc(doc: GraphDoc, oldId: string, newId: string): GraphDoc {
  const clean = newId.trim();
  if (!clean || clean === oldId || !doc.sinks[oldId] || doc.sinks[clean]) return doc;
  const next = cloneDoc(doc);
  next.sinks[clean] = next.sinks[oldId];
  delete next.sinks[oldId];
  if (next.ui[`sink:${oldId}`]) {
    next.ui[`sink:${clean}`] = next.ui[`sink:${oldId}`];
    delete next.ui[`sink:${oldId}`];
  }
  return next;
}

export function deleteFlowItemFromScope(
  doc: GraphDoc,
  subgraphId: string | null,
  flowId: string,
): GraphDoc {
  if (flowId === "sg:inputs" || flowId === "sg:output") return doc;
  const next = cloneDoc(doc);
  if (!subgraphId && flowId.startsWith("sink:")) {
    const sid = flowId.slice(5);
    delete next.sinks[sid];
    delete next.ui[flowId];
    return next;
  }

  const nodeMap = getScopeNodes(next, subgraphId);
  const uiMap = getScopeUi(next, subgraphId);
  delete nodeMap[flowId];
  delete uiMap[flowId];

  for (const spec of Object.values(nodeMap)) {
    replaceRefsInNode(spec, (v) => (v === flowId ? undefined : v));
  }

  if (subgraphId) {
    const def = next.subgraphs[subgraphId];
    if (def.output === flowId) {
      def.output = Object.keys(def.nodes)[0] ?? "";
    }
    for (const [pk, ps] of Object.entries(def.params)) {
      if (ps.target.startsWith(`${flowId}.`)) {
        delete def.params[pk];
      }
    }
  } else {
    for (const sink of Object.values(next.sinks)) {
      if (sink.root === flowId) sink.root = "";
    }
  }
  return next;
}

/**
 * ComfyUI-style "Pack selected nodes into Subgraph":
 * Extracts selected VFS nodes into a self-contained `[subgraphs.<defId>]` definition,
 * auto-creates input ports for edges entering the selection, picks the exit node as `output`,
 * and rewires external consumers to the new subgraph instance.
 */
export function packNodesIntoSubgraph(
  doc: GraphDoc,
  subgraphId: string | null,
  selectedFlowIds: string[],
  preferredName = "pipeline",
): { ok: true; doc: GraphDoc; defId: string; instanceId: string } | { ok: false; error: string } {
  const scopeNodes = getScopeNodes(doc, subgraphId);
  const nodeIds = selectedFlowIds.filter(
    (id) => !id.startsWith("sink:") && !id.startsWith("sg:") && Boolean(scopeNodes[id]),
  );
  if (nodeIds.length === 0) {
    return { ok: false, error: "Select at least one VFS node to pack into a subgraph." };
  }
  const selSet = new Set(nodeIds);

  // Determine which selected nodes feed external nodes/sinks/output
  const externalConsumers = new Set<string>();
  for (const [id, spec] of Object.entries(scopeNodes)) {
    if (selSet.has(id)) continue;
    for (const inp of getNodeInputs(spec)) {
      if (selSet.has(inp.target)) externalConsumers.add(inp.target);
    }
  }
  if (subgraphId) {
    const parentOut = doc.subgraphs[subgraphId]?.output;
    if (parentOut && selSet.has(parentOut)) externalConsumers.add(parentOut);
  } else {
    for (const sink of Object.values(doc.sinks)) {
      if (selSet.has(sink.root)) externalConsumers.add(sink.root);
    }
  }

  if (externalConsumers.size > 1) {
    return {
      ok: false,
      error: `Selected nodes have ${externalConsumers.size} separate outputs (${[...externalConsumers].join(", ")}). A subgraph has a single VFS output.`,
    };
  }

  // Pick single output node: the external exit node, or a leaf inside the selection
  let outputNodeId = [...externalConsumers][0];
  if (!outputNodeId) {
    const consumedInternally = new Set<string>();
    for (const id of nodeIds) {
      for (const inp of getNodeInputs(scopeNodes[id])) {
        if (selSet.has(inp.target)) consumedInternally.add(inp.target);
      }
    }
    outputNodeId = nodeIds.find((id) => !consumedInternally.has(id)) ?? nodeIds[nodeIds.length - 1];
  }

  const next = cloneDoc(doc);
  const nextScopeNodes = getScopeNodes(next, subgraphId);
  const nextScopeUi = getScopeUi(next, subgraphId);

  const defId = generateUniqueId(preferredName, next.subgraphs);
  const instanceId = generateUniqueId(defId, nextScopeNodes);

  // Discover external upstream sources entering the selection -> create named input ports
  const extToPort = new Map<string, string>();
  const inputsList: string[] = [];
  const instBindings: Record<string, string> = {};
  const innerNodes: Record<string, RawNodeSpec> = {};
  const innerUi: Record<string, NodePos> = {};

  let sumX = 0;
  let sumY = 0;
  let countPos = 0;
  const fallbackPos = subgraphId
    ? autoLayoutSubgraph(next.subgraphs[subgraphId])
    : autoLayoutDoc(next);

  for (const id of nodeIds) {
    const copy = JSON.parse(JSON.stringify(nextScopeNodes[id])) as RawNodeSpec;
    replaceRefsInNode(copy, (ref) => {
      if (selSet.has(ref)) return ref;
      let port = extToPort.get(ref);
      if (!port) {
        const cleanBase = ref.replace(/^\$/, "").replace(/[^a-zA-Z0-9_-]/g, "_") || "in";
        let candidate = cleanBase;
        let n = 2;
        while (inputsList.includes(candidate)) {
          candidate = `${cleanBase}_${n++}`;
        }
        port = candidate;
        extToPort.set(ref, port);
        inputsList.push(port);
        instBindings[port] = ref;
      }
      return `$${port}`;
    });
    innerNodes[id] = copy;

    const p = nextScopeUi[id] ?? fallbackPos[id];
    if (p) {
      innerUi[id] = { x: p.x, y: p.y };
      sumX += p.x;
      sumY += p.y;
      countPos++;
    }
    delete nextScopeNodes[id];
    delete nextScopeUi[id];
  }

  const def: SubgraphDef = {
    inputs: inputsList,
    output: outputNodeId,
    params: {},
    nodes: innerNodes,
    ui: autoLayoutNodes(innerNodes, [], { includeSubgraphBoundaries: true }),
  };
  next.subgraphs[defId] = def;

  // Insert subgraph instance at centroid
  const instParams: Record<string, unknown> = { subgraph: defId };
  if (Object.keys(instBindings).length > 0) {
    instParams.inputs = instBindings;
  }
  nextScopeNodes[instanceId] = { kind: "subgraph", params: instParams };
  nextScopeUi[instanceId] =
    countPos > 0
      ? { x: Math.round(sumX / countPos), y: Math.round(sumY / countPos) }
      : { x: 240, y: 160 };

  // Rewire external nodes / sinks / parent output from `outputNodeId` -> `instanceId`
  for (const [id, spec] of Object.entries(nextScopeNodes)) {
    if (id === instanceId) continue;
    replaceRefsInNode(spec, (ref) => (ref === outputNodeId ? instanceId : ref));
  }
  if (subgraphId) {
    if (next.subgraphs[subgraphId].output === outputNodeId) {
      next.subgraphs[subgraphId].output = instanceId;
    }
  } else {
    for (const sink of Object.values(next.sinks)) {
      if (sink.root === outputNodeId) sink.root = instanceId;
    }
  }

  return { ok: true, doc: next, defId, instanceId };
}

/** ComfyUI-style "Unpack Subgraph": inlines a subgraph instance back into flat nodes in place. */
export function unpackSubgraphInstance(
  doc: GraphDoc,
  subgraphId: string | null,
  instId: string,
): { ok: true; doc: GraphDoc; outputNodeId: string } | { ok: false; error: string } {
  const scopeNodes = getScopeNodes(doc, subgraphId);
  const instSpec = scopeNodes[instId];
  if (!instSpec || instSpec.kind !== "subgraph") {
    return { ok: false, error: "Selected node is not a subgraph instance." };
  }
  const defId = String(instSpec.params.subgraph ?? "");
  const def = doc.subgraphs[defId];
  if (!def) {
    return { ok: false, error: `Subgraph definition '${defId}' not found.` };
  }

  const next = cloneDoc(doc);
  const nextNodes = getScopeNodes(next, subgraphId);
  const nextUi = getScopeUi(next, subgraphId);
  const basePos = nextUi[instId] ?? { x: 200, y: 140 };
  const bindings: Record<string, string> =
    instSpec.params.inputs && typeof instSpec.params.inputs === "object"
      ? (instSpec.params.inputs as Record<string, string>)
      : {};
  const overrides: Record<string, unknown> =
    instSpec.params.params && typeof instSpec.params.params === "object"
      ? (instSpec.params.params as Record<string, unknown>)
      : {};

  delete nextNodes[instId];
  delete nextUi[instId];

  // Allocate collision-free IDs in the target scope
  const idMap = new Map<string, string>();
  for (const innerId of Object.keys(def.nodes)) {
    const newId = generateUniqueId(innerId, nextNodes);
    idMap.set(innerId, newId);
    // Reserve immediately
    nextNodes[newId] = { kind: "read_only", params: {} };
  }

  // Compute promoted param overrides per inner node
  const innerOverrides = new Map<string, [string, unknown][]>();
  for (const [pName, pSpec] of Object.entries(def.params)) {
    const dot = pSpec.target.indexOf(".");
    if (dot <= 0) continue;
    const innerNode = pSpec.target.slice(0, dot);
    const fieldKey = pSpec.target.slice(dot + 1);
    const val = pName in overrides ? overrides[pName] : pSpec.default;
    if (val !== undefined) {
      const list = innerOverrides.get(innerNode) ?? [];
      list.push([fieldKey, val]);
      innerOverrides.set(innerNode, list);
    }
  }

  const defLayout = autoLayoutSubgraph(def);
  let idx = 0;
  for (const [innerId, raw] of Object.entries(def.nodes)) {
    const mappedId = idMap.get(innerId)!;
    const copy = JSON.parse(JSON.stringify(raw)) as RawNodeSpec;
    for (const [fk, fv] of innerOverrides.get(innerId) ?? []) {
      copy.params[fk] = fv;
    }
    replaceRefsInNode(copy, (ref) => {
      if (ref.startsWith("$")) {
        return bindings[ref.slice(1)] ?? undefined;
      }
      return idMap.get(ref) ?? ref;
    });
    nextNodes[mappedId] = copy;
    const rel = def.ui[innerId] ?? defLayout[innerId] ?? { x: idx * 240, y: 0 };
    nextUi[mappedId] = {
      x: Math.round(basePos.x + (rel.x - 280)),
      y: Math.round(basePos.y + (rel.y - 180)),
    };
    idx++;
  }

  const mappedOut = idMap.get(def.output) ?? [...idMap.values()][0] ?? "";
  for (const [id, spec] of Object.entries(nextNodes)) {
    if (idMap.has(id)) continue;
    replaceRefsInNode(spec, (ref) => (ref === instId ? mappedOut : ref));
  }
  if (subgraphId) {
    if (next.subgraphs[subgraphId].output === instId) {
      next.subgraphs[subgraphId].output = mappedOut;
    }
  } else {
    for (const sink of Object.values(next.sinks)) {
      if (sink.root === instId) sink.root = mappedOut;
    }
  }

  return { ok: true, doc: next, outputNodeId: mappedOut };
}

/**
 * Duplicates one or more selected nodes/sinks in the active scope, remapping internal
 * references between duplicated nodes while keeping external upstream wires intact.
 */
export function duplicateFlowItemsInScope(
  doc: GraphDoc,
  subgraphId: string | null,
  flowIds: string[],
): { doc: GraphDoc; newFlowIds: string[] } {
  const cleanIds = flowIds.filter((id) => !id.startsWith("sg:"));
  if (cleanIds.length === 0) return { doc, newFlowIds: [] };

  const next = cloneDoc(doc);
  const scopeNodes = getScopeNodes(next, subgraphId);
  const scopeUi = getScopeUi(next, subgraphId);
  const fallbackPos = subgraphId
    ? autoLayoutSubgraph(next.subgraphs[subgraphId])
    : autoLayoutDoc(next);

  const nodeIdMap = new Map<string, string>();
  const newFlowIds: string[] = [];

  for (const fid of cleanIds) {
    if (fid.startsWith("sink:")) continue;
    const spec = scopeNodes[fid];
    if (!spec) continue;
    const newId = generateUniqueId(fid, scopeNodes);
    nodeIdMap.set(fid, newId);
    scopeNodes[newId] = JSON.parse(JSON.stringify(spec)) as RawNodeSpec;
    const origPos = scopeUi[fid] ?? fallbackPos[fid] ?? { x: 200, y: 140 };
    scopeUi[newId] = { x: origPos.x + 48, y: origPos.y + 48 };
    newFlowIds.push(newId);
  }

  for (const newId of nodeIdMap.values()) {
    replaceRefsInNode(scopeNodes[newId], (ref) => nodeIdMap.get(ref) ?? ref);
  }

  if (!subgraphId) {
    for (const fid of cleanIds) {
      if (!fid.startsWith("sink:")) continue;
      const oldSinkId = fid.slice(5);
      const spec = next.sinks[oldSinkId];
      if (!spec) continue;
      const newSinkId = generateUniqueId(oldSinkId, next.sinks);
      const copy = JSON.parse(JSON.stringify(spec)) as RawSinkSpec;
      if (copy.root && nodeIdMap.has(copy.root)) {
        copy.root = nodeIdMap.get(copy.root)!;
      }
      next.sinks[newSinkId] = copy;
      const origPos = next.ui[fid] ?? fallbackPos[fid] ?? { x: 480, y: 140 };
      const newFid = `sink:${newSinkId}`;
      next.ui[newFid] = { x: origPos.x + 48, y: origPos.y + 48 };
      newFlowIds.push(newFid);
    }
  }

  return { doc: next, newFlowIds };
}

/** Removes an input port from `subgraphId` and clears `$port` references & instance bindings. */
export function removeSubgraphPortInDoc(
  doc: GraphDoc,
  subgraphId: string,
  port: string,
): GraphDoc {
  const next = cloneDoc(doc);
  const def = next.subgraphs[subgraphId];
  if (!def) return doc;
  def.inputs = def.inputs.filter((p) => p !== port);
  const refToken = `$${port}`;
  for (const spec of Object.values(def.nodes)) {
    replaceRefsInNode(spec, (v) => (v === refToken ? undefined : v));
  }
  const pruneInstances = (nodeMap: Record<string, RawNodeSpec>) => {
    for (const spec of Object.values(nodeMap)) {
      if (
        spec.kind === "subgraph" &&
        spec.params.subgraph === subgraphId &&
        spec.params.inputs &&
        typeof spec.params.inputs === "object"
      ) {
        delete (spec.params.inputs as Record<string, unknown>)[port];
      }
    }
  };
  pruneInstances(next.nodes);
  for (const sg of Object.values(next.subgraphs)) {
    pruneInstances(sg.nodes);
  }
  return next;
}

/**
 * Collects all human-readable graph issues (runtime mount errors, missing connections across
 * root & subgraphs, plus any compiler/TOML validation error not already covered).
 */
export function collectGraphIssues(
  doc: GraphDoc | null,
  backendError: string | null,
  backendErrorNode: string | null,
  sinksRuntime: SinkRuntime[] = [],
): GraphIssue[] {
  const issues: GraphIssue[] = [];
  const coveredTargets = new Set<string>();

  for (const rt of sinksRuntime) {
    if (rt.status === "failed" && rt.error) {
      issues.push({
        id: `rt:${rt.id}`,
        severity: "error",
        scope: "runtime",
        flowId: `sink:${rt.id}`,
        targetId: rt.id,
        kind: rt.kind,
        message: rt.error,
      });
    }
  }

  if (doc) {
    const checkNodes = (
      scopeNodes: Record<string, RawNodeSpec>,
      subgraphId?: string,
      sgInputs?: string[],
    ) => {
      const validRef = (ref: string) =>
        subgraphId && ref.startsWith("$")
          ? Boolean(sgInputs?.includes(ref.slice(1)))
          : Boolean(scopeNodes[ref]);
      const scope: "root" | "subgraph" = subgraphId ? "subgraph" : "root";
      const keyPrefix = subgraphId ? `sg:${subgraphId}:` : "root:";
      const pushNode = (
        id: string,
        suffix: string,
        severity: "error" | "warning",
        kind: string,
        message: string,
      ) => {
        issues.push({
          id: `${keyPrefix}${id}:${suffix}`,
          severity,
          scope,
          subgraphId,
          flowId: id,
          targetId: id,
          kind,
          message,
        });
        if (!subgraphId) coveredTargets.add(id);
      };

      for (const [id, spec] of Object.entries(scopeNodes)) {
        const meta = getNodeMeta(spec.kind);
        if (spec.kind === "subgraph") {
          const refId = String(spec.params.subgraph ?? "");
          const def = doc.subgraphs?.[refId];
          if (!def) {
            pushNode(id, "missing_sg", "error", "subgraph", `References unknown subgraph '${refId || "(empty)"}'`);
            continue;
          }
          const bound =
            spec.params.inputs && typeof spec.params.inputs === "object"
              ? (spec.params.inputs as Record<string, unknown>)
              : {};
          for (const port of def.inputs) {
            const target = typeof bound[port] === "string" ? (bound[port] as string) : "";
            if (!target || !validRef(target)) {
              pushNode(id, `port:${port}`, "warning", "subgraph", `Input '${port}' is not connected`);
            }
          }
        } else if (meta.portModel === "single") {
          const inp = typeof spec.params.input === "string" ? spec.params.input : "";
          if (!inp) {
            pushNode(id, "missing_input", "warning", spec.kind, "Missing required input VFS");
          } else if (!validRef(inp)) {
            pushNode(id, "bad_input", "error", spec.kind, `Input '${inp}' does not exist`);
          }
        } else if (meta.portModel === "overlay") {
          const layers = Array.isArray(spec.params.layers)
            ? (spec.params.layers as string[]).filter((x) => typeof x === "string" && x.length > 0)
            : [];
          if (layers.length === 0) {
            pushNode(id, "no_layers", "warning", spec.kind, "Overlay needs at least one lower layer");
          }
        } else if (meta.portModel === "combine") {
          const mounts =
            spec.params.mounts && typeof spec.params.mounts === "object"
              ? Object.keys(spec.params.mounts as Record<string, unknown>)
              : [];
          if (mounts.length === 0) {
            pushNode(id, "no_mounts", "warning", spec.kind, "Combine needs at least one mounted path");
          }
        }
      }
    };

    checkNodes(doc.nodes);

    for (const [sgId, def] of Object.entries(doc.subgraphs ?? {})) {
      checkNodes(def.nodes, sgId, def.inputs);
      if (!def.output || !def.nodes[def.output]) {
        issues.push({
          id: `sg:${sgId}:no_output`,
          severity: "warning",
          scope: "subgraph",
          subgraphId: sgId,
          flowId: "sg:output",
          targetId: sgId,
          kind: "subgraph",
          message: `Subgraph '${sgId}' has no connected output node`,
        });
      }
    }

    for (const [sid, spec] of Object.entries(doc.sinks)) {
      if (!spec.root || !doc.nodes[spec.root]) {
        issues.push({
          id: `sink:${sid}:${spec.root ? "bad_root" : "no_root"}`,
          severity: spec.root ? "error" : "warning",
          scope: "root",
          flowId: `sink:${sid}`,
          targetId: sid,
          kind: spec.kind,
          message: spec.root
            ? `Connected VFS node '${spec.root}' does not exist`
            : "Mount has no connected VFS node",
        });
        coveredTargets.add(sid);
      }
    }
  }

  if (backendError && !(backendErrorNode && coveredTargets.has(backendErrorNode))) {
    const isSink = Boolean(doc && backendErrorNode && doc.sinks[backendErrorNode]);
    const isNode = Boolean(doc && backendErrorNode && doc.nodes[backendErrorNode]);
    issues.push({
      id: `backend:${backendErrorNode ?? "toml"}`,
      severity: "error",
      scope: isSink || isNode ? "root" : "toml",
      flowId: isSink ? `sink:${backendErrorNode}` : isNode ? backendErrorNode! : undefined,
      targetId: backendErrorNode ?? "TOML",
      kind: isSink
        ? doc!.sinks[backendErrorNode!].kind
        : isNode
          ? doc!.nodes[backendErrorNode!].kind
          : undefined,
      message: backendError,
    });
  }

  return issues;
}
