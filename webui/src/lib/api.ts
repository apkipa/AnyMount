export type MetricUnit = "count" | "bytes" | "percent" | "text" | "bool";

export interface NodeMetric {
  key: string;
  label: string;
  unit: MetricUnit;
  value: number | boolean | string;
}

export type ParamKind =
  | "string"
  | "byte_size"
  | "duration"
  | "integer"
  | "boolean"
  | "enum"
  | "string_list"
  | "code";

export interface ParamOption {
  value: string;
  label: string;
}

export interface ParamDescriptor {
  key: string;
  label: string;
  kind: ParamKind;
  required?: boolean;
  advanced?: boolean;
  secret?: boolean;
  default?: boolean | number | string | string[];
  placeholder?: string;
  description?: string;
  options?: ParamOption[];
}

export interface NodeDescriptor {
  kind: string;
  label: string;
  category: "source" | "operator";
  port_model: "none" | "single" | "overlay" | "combine";
  description: string;
  params: ParamDescriptor[];
}

export interface SinkDescriptor {
  kind: string;
  label: string;
  exec_model: string;
  platform_only?: "windows" | "linux";
  description: string;
  params: ParamDescriptor[];
}

export interface ArchiveFormatInfo {
  id: string;
  display_name?: string;
  default_suffixes: string[];
  default_enabled?: boolean;
  params?: ParamDescriptor[];
}

export interface WasmPluginInfo {
  id: string;
  name: string;
  description?: string;
  input_exts: string[];
  output_ext: string;
  params?: ParamDescriptor[];
}

export interface ScriptPresetDto {
  id: string;
  name: string;
  description: string;
  suffixes: string[];
  magics: string[];
  origin: "builtin" | "user" | string;
  source: string;
}

export interface ScriptsResponseDto {
  scripts_dir: string;
  api_reference: string;
  presets: ScriptPresetDto[];
}

export interface SchemaResponse {
  version: number;
  platform: "windows" | "linux" | "macos" | "other";
  features: string[];
  archive_formats: ArchiveFormatInfo[];
  wasm_plugins?: WasmPluginInfo[];
  nodes: NodeDescriptor[];
  sinks: SinkDescriptor[];
}

export interface HealthResponse {
  version: string;
  platform: "windows" | "linux" | "macos" | "other";
  pid: number;
  uptime_secs: number;
  addr: string;
  home_dir: string;
  home_mode: string;
  webui_enabled: boolean;
  graph_count: number;
  active_sink_count: number;
  features: string[];
  node_kinds: string[];
  sink_kinds: string[];
}

export interface NodePos {
  x: number;
  y: number;
}

export interface RawNodeSpec {
  kind: string;
  params: Record<string, unknown>;
}

export interface RawSinkSpec {
  kind: string;
  root: string;
  params: Record<string, unknown>;
}

export interface SubgraphParamSpec {
  target: string;
  default?: unknown;
}

export interface SubgraphDef {
  inputs: string[];
  output: string;
  params: Record<string, SubgraphParamSpec>;
  nodes: Record<string, RawNodeSpec>;
  ui: Record<string, NodePos>;
}

export interface GraphDoc {
  version: number;
  autostart: boolean;
  subgraphs: Record<string, SubgraphDef>;
  nodes: Record<string, RawNodeSpec>;
  sinks: Record<string, RawSinkSpec>;
  ui: Record<string, NodePos>;
}

export interface SinkRuntime {
  id: string;
  kind: string;
  root: string;
  status: "running" | "stopped" | "unmounted" | "failed";
  endpoint: string | null;
  error: string | null;
  metrics?: NodeMetric[];
}

export interface GraphNodeSummary {
  id: string;
  kind: string;
  inputs: string[];
  is_terminal: boolean;
  exclusive_owner: string | null;
  writable: boolean;
  mutability?: string;
  case_semantics?: string;
  metrics?: NodeMetric[];
}

export interface GraphStatsResponse {
  name: string;
  status: "running" | "partial" | "stopped" | "failed";
  nodes: GraphNodeSummary[];
  sinks: SinkRuntime[];
}

export interface GraphSummary {
  name: string;
  in_home: boolean;
  source_path: string | null;
  autostart: boolean;
  status: "running" | "partial" | "stopped" | "failed";
  error: string | null;
  node_count: number;
  nodes: GraphNodeSummary[];
  sinks: SinkRuntime[];
}

export interface GraphDetail {
  summary: GraphSummary;
  toml: string;
  doc: GraphDoc | null;
  exclusive_nodes: Record<string, string>;
}

export interface ValidateResponse {
  ok: boolean;
  autostart: boolean;
  doc: GraphDoc | null;
  exclusive_nodes: Record<string, string>;
  error: string | null;
  error_node: string | null;
}

export interface LsEntry {
  name: string;
  is_dir: boolean;
  size: number | null;
  modified_ms: number | null;
  readonly: boolean;
}

export interface LsResponse {
  graph: string;
  node: string;
  path: string;
  writable: boolean;
  exclusive_owner: string | null;
  entries: LsEntry[];
}

export interface VfsCopyResponse {
  files_copied: number;
  dirs_created: number;
  bytes_copied: number;
}

export interface LogEntry {
  seq: number;
  ts_ms: number;
  level: string;
  target: string;
  message: string;
}

async function throwHttpError(resp: Response): Promise<never> {
  const text = await resp.text();
  let msg = `HTTP ${resp.status}`;
  try {
    const parsed = JSON.parse(text);
    if (parsed?.error) msg = parsed.error;
  } catch {
    if (text) msg = text;
  }
  throw new Error(msg);
}

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const resp = await fetch(url, {
    ...init,
    headers: {
      "Content-Type": "application/json",
      ...(init?.headers ?? {}),
    },
  });
  if (!resp.ok) {
    await throwHttpError(resp);
  }
  const text = await resp.text();
  return (text ? JSON.parse(text) : undefined) as T;
}

export const api = {
  health(): Promise<HealthResponse> {
    return requestJson<HealthResponse>("/api/v1/health");
  },

  schema(): Promise<SchemaResponse> {
    return requestJson<SchemaResponse>("/api/v1/schema");
  },

  listScripts(): Promise<ScriptsResponseDto> {
    return requestJson<ScriptsResponseDto>("/api/v1/scripts");
  },

  saveScript(id: string, source: string): Promise<ScriptPresetDto> {
    return requestJson<ScriptPresetDto>(`/api/v1/scripts/${encodeURIComponent(id)}`, {
      method: "PUT",
      body: JSON.stringify({ source }),
    });
  },

  deleteScript(id: string): Promise<{ ok: boolean }> {
    return requestJson<{ ok: boolean }>(`/api/v1/scripts/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
  },

  shutdown(): Promise<{ ok: boolean }> {
    return requestJson<{ ok: boolean }>("/api/v1/shutdown", { method: "POST" });
  },

  listGraphs(): Promise<GraphSummary[]> {
    return requestJson<GraphSummary[]>("/api/v1/graphs");
  },

  getGraph(name: string): Promise<GraphDetail> {
    return requestJson<GraphDetail>(`/api/v1/graphs/${encodeURIComponent(name)}`);
  },

  graphStats(name: string): Promise<GraphStatsResponse> {
    return requestJson<GraphStatsResponse>(
      `/api/v1/graphs/${encodeURIComponent(name)}/stats`,
    );
  },

  validateToml(toml: string): Promise<ValidateResponse> {
    return requestJson<ValidateResponse>("/api/v1/validate", {
      method: "POST",
      body: JSON.stringify({ toml }),
    });
  },

  renderToml(doc: GraphDoc): Promise<{ toml: string }> {
    return requestJson<{ toml: string }>("/api/v1/render-toml", {
      method: "POST",
      body: JSON.stringify({ doc }),
    });
  },

  saveGraph(
    name: string,
    payload: { toml?: string; doc?: GraphDoc; start?: boolean; reload?: boolean },
  ): Promise<GraphSummary> {
    return requestJson<GraphSummary>(`/api/v1/graphs/${encodeURIComponent(name)}`, {
      method: "PUT",
      body: JSON.stringify(payload),
    });
  },

  deleteGraph(name: string): Promise<{ ok: boolean }> {
    return requestJson<{ ok: boolean }>(`/api/v1/graphs/${encodeURIComponent(name)}`, {
      method: "DELETE",
    });
  },

  startGraph(name: string, sinks: string[] = []): Promise<GraphSummary> {
    return requestJson<GraphSummary>(`/api/v1/graphs/${encodeURIComponent(name)}/start`, {
      method: "POST",
      body: JSON.stringify({ sinks }),
    });
  },

  stopGraph(name: string, sink?: string): Promise<GraphSummary> {
    return requestJson<GraphSummary>(`/api/v1/graphs/${encodeURIComponent(name)}/stop`, {
      method: "POST",
      body: JSON.stringify({ sink: sink ?? null }),
    });
  },

  listDir(graph: string, node: string, path: string): Promise<LsResponse> {
    const q = new URLSearchParams({ node, path });
    return requestJson<LsResponse>(`/api/v1/graphs/${encodeURIComponent(graph)}/ls?${q}`);
  },

  async readSlice(
    graph: string,
    node: string,
    path: string,
    offset = 0,
    len = 131072,
  ): Promise<{ bytes: Uint8Array; totalSize: number | null }> {
    const q = new URLSearchParams({
      node,
      path,
      offset: String(offset),
      len: String(len),
    });
    const resp = await fetch(`/api/v1/graphs/${encodeURIComponent(graph)}/read?${q}`);
    if (!resp.ok) {
      await throwHttpError(resp);
    }
    const totalHeader = resp.headers.get("x-anymount-total-size");
    const totalSize = totalHeader != null ? Number(totalHeader) : null;
    const buf = await resp.arrayBuffer();
    return { bytes: new Uint8Array(buf), totalSize };
  },

  downloadUrl(graph: string, node: string, path: string): string {
    const q = new URLSearchParams({ node, path, download: "1" });
    return `/api/v1/graphs/${encodeURIComponent(graph)}/read?${q}`;
  },

  mkdir(graph: string, node: string, path: string): Promise<{ ok: boolean }> {
    return requestJson<{ ok: boolean }>(`/api/v1/graphs/${encodeURIComponent(graph)}/mkdir`, {
      method: "POST",
      body: JSON.stringify({ node, path }),
    });
  },

  rename(
    graph: string,
    node: string,
    from: string,
    to: string,
    replace = false,
  ): Promise<{ ok: boolean }> {
    return requestJson<{ ok: boolean }>(`/api/v1/graphs/${encodeURIComponent(graph)}/rename`, {
      method: "POST",
      body: JSON.stringify({ node, from, to, replace }),
    });
  },

  remove(graph: string, node: string, path: string, recursive = true): Promise<{ ok: boolean }> {
    return requestJson<{ ok: boolean }>(`/api/v1/graphs/${encodeURIComponent(graph)}/delete`, {
      method: "POST",
      body: JSON.stringify({ node, path, recursive }),
    });
  },

  async uploadFile(graph: string, node: string, path: string, file: File): Promise<void> {
    const q = new URLSearchParams({ node, path });
    const resp = await fetch(`/api/v1/graphs/${encodeURIComponent(graph)}/upload?${q}`, {
      method: "PUT",
      body: file,
    });
    if (!resp.ok) {
      await throwHttpError(resp);
    }
  },

  copyVfs(payload: {
    src_graph: string;
    src_node: string;
    src_paths: string[];
    dst_graph: string;
    dst_node: string;
    dst_dir: string;
    overwrite?: boolean;
  }): Promise<VfsCopyResponse> {
    return requestJson<VfsCopyResponse>("/api/v1/vfs/copy", {
      method: "POST",
      body: JSON.stringify(payload),
    });
  },

  recentLogs(limit = 300): Promise<{ entries: LogEntry[] }> {
    return requestJson<{ entries: LogEntry[] }>(`/api/v1/logs?limit=${limit}`);
  },
};
