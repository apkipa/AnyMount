<script lang="ts">
  import {
    ArrowDown,
    ArrowUp,
    Check,
    ChevronDown,
    ChevronRight,
    Plus,
    Trash2,
  } from "@lucide/svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import Select from "$lib/components/ui/Select.svelte";
  import Badge from "$lib/components/ui/Badge.svelte";
  import type { ArchiveFormatInfo, ParamDescriptor, WasmPluginInfo } from "$lib/api";
  import { cn } from "$lib/utils";

  type RuleKind = "unpack" | "xor" | "wasm" | "mux_mkv";
  type RawRule = Record<string, unknown>;

  interface Props {
    kind: RuleKind;
    rules: RawRule[];
    archiveFormats?: ArchiveFormatInfo[];
    wasmPlugins?: WasmPluginInfo[];
    defaultWasmPluginId?: string;
    onChange: (next: RawRule[]) => void;
  }

  let {
    kind,
    rules,
    archiveFormats = [],
    wasmPlugins = [],
    defaultWasmPluginId = "",
    onChange,
  }: Props = $props();

  let open = $state(false);
  let initialized = false;

  $effect(() => {
    if (!initialized) {
      initialized = true;
      if (rules.length > 0) open = true;
    }
  });

  function cloneRules(): RawRule[] {
    return rules.map((r) => JSON.parse(JSON.stringify(r)) as RawRule);
  }

  function addRule() {
    open = true;
    const next = cloneRules();
    next.push({ match: "" });
    onChange(next);
  }

  function removeRule(idx: number) {
    const next = cloneRules();
    next.splice(idx, 1);
    onChange(next);
  }

  function moveRule(idx: number, delta: number) {
    const target = idx + delta;
    if (target < 0 || target >= rules.length) return;
    const next = cloneRules();
    [next[idx], next[target]] = [next[target], next[idx]];
    onChange(next);
  }

  function patchRule(idx: number, fn: (rule: RawRule) => void) {
    const next = cloneRules();
    const rule = next[idx];
    if (!rule) return;
    fn(rule);
    onChange(next);
  }

  function formatMatcherField(val: unknown): string {
    if (typeof val === "string") return val;
    if (Array.isArray(val)) {
      return val.filter((v): v is string => typeof v === "string").join("\n");
    }
    return "";
  }

  function setMatcherField(idx: number, key: "match" | "regex", raw: string) {
    patchRule(idx, (rule) => {
      const lines = raw
        .split(/\r?\n/)
        .map((s) => s.trim())
        .filter(Boolean);
      if (lines.length === 0) {
        if (key === "match" && !rule.regex) {
          rule.match = "";
        } else {
          delete rule[key];
        }
      } else if (lines.length === 1) {
        rule[key] = lines[0];
      } else {
        rule[key] = lines;
      }
    });
  }

  function getEnabledSelectValue(rule: RawRule): string {
    if (rule.enabled === true) return "true";
    if (rule.enabled === false) return "false";
    return "__inherit__";
  }

  function setEnabledSelectValue(idx: number, val: string) {
    patchRule(idx, (rule) => {
      if (val === "true") rule.enabled = true;
      else if (val === "false") rule.enabled = false;
      else delete rule.enabled;
    });
  }

  function toggleRuleFormat(idx: number, fmtId: string) {
    patchRule(idx, (rule) => {
      const cur = Array.isArray(rule.formats) ? [...(rule.formats as string[])] : [];
      const pos = cur.indexOf(fmtId);
      if (pos >= 0) cur.splice(pos, 1);
      else cur.push(fmtId);
      if (cur.length === 0) delete rule.formats;
      else rule.formats = cur;
    });
  }

  function resolveRuleWasmPlugin(rule: RawRule): WasmPluginInfo | null {
    const id = typeof rule.plugin === "string" && rule.plugin ? rule.plugin : defaultWasmPluginId;
    if (!id) return null;
    return wasmPlugins.find((p) => p.id === id) ?? null;
  }

  function getRulePluginParam(rule: RawRule, key: string): unknown {
    if (rule.params && typeof rule.params === "object") {
      return (rule.params as Record<string, unknown>)[key];
    }
    return undefined;
  }

  function setRulePluginParam(idx: number, p: ParamDescriptor, rawValue: unknown) {
    patchRule(idx, (rule) => {
      const prev =
        rule.params && typeof rule.params === "object"
          ? { ...(rule.params as Record<string, unknown>) }
          : {};
      if (
        rawValue === undefined ||
        rawValue === null ||
        rawValue === "" ||
        rawValue === "__inherit__" ||
        (Array.isArray(rawValue) && rawValue.length === 0)
      ) {
        delete prev[p.key];
      } else {
        prev[p.key] = rawValue;
      }
      if (Object.keys(prev).length === 0) {
        delete rule.params;
      } else {
        rule.params = prev;
      }
    });
  }

  const matchPlaceholder = $derived(
    kind === "unpack"
      ? "**/*.bundle/** or **/*.bundle"
      : kind === "xor"
        ? "**/assets_01.bundle"
        : "**/*.hca",
  );
</script>

<div class="rounded-lg border border-border/80 bg-muted/15">
  <div class="flex items-center justify-between gap-2 px-2.5 py-1.5">
    <button
      type="button"
      onclick={() => (open = !open)}
      class="flex min-w-0 flex-1 items-center gap-1.5 py-0.5 text-left text-[11px] font-medium text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
    >
      {#if open}
        <ChevronDown class="h-3.5 w-3.5 shrink-0" />
      {:else}
        <ChevronRight class="h-3.5 w-3.5 shrink-0" />
      {/if}
      <span>Path Rules</span>
      {#if rules.length > 0}
        <Badge variant="secondary" class="px-1.5 py-0 text-[9.5px]">
          {rules.length}
        </Badge>
      {/if}
    </button>
    <button
      type="button"
      onclick={addRule}
      title="Add path override rule"
      class="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[10.5px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground cursor-pointer"
    >
      <Plus class="h-3 w-3" />
      Add
    </button>
  </div>

  {#if open}
    <div class="space-y-2.5 border-t border-border/70 px-2.5 py-2.5">
      {#if rules.length === 0}
        <p class="text-[10.5px] leading-relaxed text-muted-foreground">
          Override behavior per glob/regex path (evaluated top to bottom; later rules override earlier ones).
        </p>
      {:else}
        {#each rules as rule, idx (idx)}
          {@const matchVal = formatMatcherField(rule.match)}
          {@const regexVal = formatMatcherField(rule.regex)}
          <div class="space-y-2 rounded-md border border-border bg-background/85 p-2">
            <!-- Rule header -->
            <div class="flex items-center justify-between gap-1">
              <span class="font-mono text-[10px] font-semibold text-muted-foreground">
                Rule #{idx + 1}
              </span>
              <div class="flex items-center gap-0.5">
                <button
                  type="button"
                  onclick={() => moveRule(idx, -1)}
                  disabled={idx === 0}
                  title="Move up"
                  class="rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-30 cursor-pointer"
                >
                  <ArrowUp class="h-3 w-3" />
                </button>
                <button
                  type="button"
                  onclick={() => moveRule(idx, 1)}
                  disabled={idx === rules.length - 1}
                  title="Move down"
                  class="rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-30 cursor-pointer"
                >
                  <ArrowDown class="h-3 w-3" />
                </button>
                <button
                  type="button"
                  onclick={() => removeRule(idx)}
                  title="Delete rule"
                  class="rounded p-0.5 text-muted-foreground hover:text-destructive cursor-pointer"
                >
                  <Trash2 class="h-3 w-3" />
                </button>
              </div>
            </div>

            <!-- Match glob -->
            <div class="space-y-1">
              <label for={`rule-${idx}-match`} class="text-[10.5px] font-medium text-muted-foreground">
                Match path (glob)
              </label>
              {#if Array.isArray(rule.match) && rule.match.length > 1}
                <textarea
                  id={`rule-${idx}-match`}
                  rows={Math.min(4, rule.match.length + 1)}
                  value={matchVal}
                  placeholder={matchPlaceholder}
                  oninput={(e) => setMatcherField(idx, "match", e.currentTarget.value)}
                  class="w-full rounded-md border border-input bg-background px-2 py-1 font-mono text-[11px] text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                ></textarea>
              {:else}
                <Input
                  id={`rule-${idx}-match`}
                  value={matchVal}
                  placeholder={matchPlaceholder}
                  class="h-7 font-mono text-[11px]"
                  oninput={(e) => setMatcherField(idx, "match", e.currentTarget.value)}
                />
              {/if}
            </div>

            <!-- Optional regex -->
            <div class="space-y-1">
              <label for={`rule-${idx}-regex`} class="text-[10.5px] font-medium text-muted-foreground">
                Regex (optional)
              </label>
              <Input
                id={`rule-${idx}-regex`}
                value={regexVal}
                placeholder="Optional regex pattern"
                class="h-7 font-mono text-[11px]"
                oninput={(e) => setMatcherField(idx, "regex", e.currentTarget.value)}
              />
            </div>

            <!-- Enabled tri-state -->
            <div class="space-y-1">
              <span class="text-[10.5px] font-medium text-muted-foreground">Action</span>
              <Select
                value={getEnabledSelectValue(rule)}
                options={[
                  { value: "__inherit__", label: "Inherit default" },
                  { value: "true", label: "Enable for matched paths" },
                  { value: "false", label: "Disable / skip matched paths" },
                ]}
                onValueChange={(v) => setEnabledSelectValue(idx, v)}
              />
            </div>

            {#if kind === "xor"}
              <div class="space-y-1">
                <label for={`rule-${idx}-key`} class="text-[10.5px] font-medium text-muted-foreground">
                  Override key (hex)
                </label>
                <Input
                  id={`rule-${idx}-key`}
                  value={typeof rule.key_hex === "string" ? rule.key_hex : ""}
                  placeholder="Inherit default key (e.g. 53)"
                  class="h-7 font-mono text-[11px]"
                  oninput={(e) => {
                    const val = e.currentTarget.value.trim();
                    patchRule(idx, (r) => {
                      if (!val) delete r.key_hex;
                      else r.key_hex = val;
                    });
                  }}
                />
              </div>
            {:else if kind === "unpack"}
              <!-- Unpack nested archives override -->
              <div class="space-y-1">
                <span class="text-[10.5px] font-medium text-muted-foreground">
                  Unpack nested archives
                </span>
                <Select
                  value={rule.recursive === true
                    ? "true"
                    : rule.recursive === false
                      ? "false"
                      : "__inherit__"}
                  options={[
                    { value: "__inherit__", label: "Inherit default" },
                    { value: "true", label: "Enable nested unpacking" },
                    { value: "false", label: "Disable nested unpacking" },
                  ]}
                  onValueChange={(v) => {
                    patchRule(idx, (r) => {
                      if (v === "true") r.recursive = true;
                      else if (v === "false") r.recursive = false;
                      else delete r.recursive;
                    });
                  }}
                />
              </div>

              <!-- Detection mode override -->
              <div class="space-y-1">
                <span class="text-[10.5px] font-medium text-muted-foreground">Detection mode</span>
                <Select
                  value={typeof rule.detect === "string" ? rule.detect : "__inherit__"}
                  options={[
                    { value: "__inherit__", label: "Inherit default" },
                    { value: "suffix", label: "By suffix (fast)" },
                    { value: "magic", label: "By file header (magic)" },
                  ]}
                  onValueChange={(v) => {
                    patchRule(idx, (r) => {
                      if (v === "__inherit__") delete r.detect;
                      else r.detect = v;
                    });
                  }}
                />
              </div>

              <!-- Optional formats override chips (fixed checkbox slot, zero layout shift) -->
              {#if archiveFormats.length > 0}
                {@const ruleFmts = Array.isArray(rule.formats) ? (rule.formats as string[]) : []}
                <div class="space-y-1">
                  <div class="flex min-h-4 items-center justify-between gap-2">
                    <span class="text-[10.5px] font-medium text-muted-foreground">
                      Override formats
                    </span>
                    {#if ruleFmts.length > 0}
                      <button
                        type="button"
                        onclick={() => patchRule(idx, (r) => { delete r.formats; })}
                        class="text-[10px] leading-4 text-muted-foreground hover:text-foreground cursor-pointer"
                      >
                        Inherit
                      </button>
                    {:else}
                      <span class="text-[10px] leading-4 text-muted-foreground/70">Inherit</span>
                    {/if}
                  </div>
                  <div class="flex flex-wrap gap-1">
                    {#each archiveFormats as fmt (fmt.id)}
                      {@const isOn = ruleFmts.includes(fmt.id)}
                      {@const isPreset = fmt.default_enabled === false}
                      <button
                        type="button"
                        aria-pressed={isOn}
                        onclick={() => toggleRuleFormat(idx, fmt.id)}
                        class={cn(
                          "inline-flex items-center gap-1 rounded border px-1.5 py-0.5 text-[10.5px] font-medium transition-colors cursor-pointer",
                          isOn
                            ? isPreset
                              ? "border-violet-500/60 bg-violet-500/15 text-violet-700 dark:text-violet-300"
                              : "border-emerald-500/60 bg-emerald-500/15 text-emerald-700 dark:text-emerald-300"
                            : "border-border bg-background text-muted-foreground hover:border-foreground/30 hover:text-foreground",
                        )}
                      >
                        <span
                          class={cn(
                            "inline-flex h-2.5 w-2.5 shrink-0 items-center justify-center rounded-[2px] border transition-colors",
                            isOn
                              ? isPreset
                                ? "border-violet-600 bg-violet-600 text-white dark:border-violet-400 dark:bg-violet-500 dark:text-zinc-950"
                                : "border-emerald-600 bg-emerald-600 text-white dark:border-emerald-400 dark:bg-emerald-500 dark:text-zinc-950"
                              : "border-muted-foreground/45 bg-transparent",
                          )}
                        >
                          <Check class={cn("h-2 w-2 stroke-[3] transition-opacity", isOn ? "opacity-100" : "opacity-0")} />
                        </span>
                        <span class="font-mono">{fmt.id}</span>
                      </button>
                    {/each}
                  </div>
                </div>
              {/if}

              <!-- Optional password override -->
              <div class="space-y-1">
                <label for={`rule-${idx}-pw`} class="text-[10.5px] font-medium text-muted-foreground">
                  Override password
                </label>
                <Input
                  id={`rule-${idx}-pw`}
                  value={typeof rule.password === "string" ? rule.password : ""}
                  placeholder="Inherit default password"
                  class="h-7 font-mono text-[11px]"
                  oninput={(e) => {
                    const val = e.currentTarget.value;
                    patchRule(idx, (r) => {
                      if (!val) delete r.password;
                      else r.password = val;
                    });
                  }}
                />
              </div>
            {:else if kind === "wasm"}
              {@const rulePlug = resolveRuleWasmPlugin(rule)}
              {#if wasmPlugins.length > 0}
                <div class="space-y-1">
                  <span class="text-[10.5px] font-medium text-muted-foreground">Override plugin</span>
                  <Select
                    value={typeof rule.plugin === "string" ? rule.plugin : "__inherit__"}
                    options={[
                      { value: "__inherit__", label: "Inherit default" },
                      ...wasmPlugins.map((p) => ({ value: p.id, label: `${p.id} — ${p.name}` })),
                    ]}
                    onValueChange={(v) => {
                      patchRule(idx, (r) => {
                        if (v === "__inherit__") delete r.plugin;
                        else r.plugin = v;
                      });
                    }}
                  />
                </div>
              {/if}
              {#if rulePlug && (rulePlug.params?.length ?? 0) > 0}
                <div class="space-y-1.5 border-t border-border/60 pt-1.5">
                  <span class="text-[10px] font-medium text-muted-foreground">
                    Override {rulePlug.id} params
                  </span>
                  {#each rulePlug.params ?? [] as p (p.key)}
                    {@const cur = getRulePluginParam(rule, p.key)}
                    <div class="space-y-1">
                      <label for={`rule-${idx}-wp-${p.key}`} class="text-[10.5px] font-medium text-muted-foreground">
                        {p.label}
                      </label>
                      {#if p.kind === "boolean"}
                        <Select
                          value={cur === true ? "true" : cur === false ? "false" : "__inherit__"}
                          options={[
                            { value: "__inherit__", label: "Inherit default" },
                            { value: "true", label: "Enabled (true)" },
                            { value: "false", label: "Disabled (false)" },
                          ]}
                          onValueChange={(v) =>
                            setRulePluginParam(
                              idx,
                              p,
                              v === "__inherit__" ? undefined : v === "true",
                            )}
                        />
                      {:else if p.kind === "enum" && p.options && p.options.length > 0}
                        <Select
                          value={typeof cur === "string" ? cur : "__inherit__"}
                          options={[{ value: "__inherit__", label: "Inherit default" }, ...p.options]}
                          onValueChange={(v) => setRulePluginParam(idx, p, v)}
                        />
                      {:else if p.kind === "string_list"}
                        <Input
                          id={`rule-${idx}-wp-${p.key}`}
                          value={Array.isArray(cur) ? cur.join(", ") : typeof cur === "string" ? cur : ""}
                          placeholder={p.placeholder ?? "Inherit default (comma-separated)"}
                          class="h-7 font-mono text-[11px]"
                          oninput={(e) => {
                            const items = e.currentTarget.value
                              .split(",")
                              .map((s) => s.trim())
                              .filter(Boolean);
                            setRulePluginParam(idx, p, items);
                          }}
                        />
                      {:else}
                        <Input
                          id={`rule-${idx}-wp-${p.key}`}
                          value={cur !== undefined && cur !== null ? String(cur) : ""}
                          placeholder={p.placeholder ?? "Inherit default"}
                          class="h-7 font-mono text-[11px]"
                          oninput={(e) => {
                            const raw = e.currentTarget.value.trim();
                            if (!raw) {
                              setRulePluginParam(idx, p, undefined);
                            } else if (p.kind === "integer") {
                              const n = Number(raw);
                              setRulePluginParam(idx, p, Number.isFinite(n) ? Math.trunc(n) : raw);
                            } else {
                              setRulePluginParam(idx, p, raw);
                            }
                          }}
                        />
                      {/if}
                    </div>
                  {/each}
                </div>
              {/if}
            {:else if kind === "mux_mkv"}
              <div class="grid grid-cols-2 gap-1.5">
                <div class="space-y-1">
                  <span class="text-[10.5px] font-medium text-muted-foreground">Detection</span>
                  <Select
                    value={typeof rule.detect === "string" ? rule.detect : "__inherit__"}
                    options={[
                      { value: "__inherit__", label: "Inherit" },
                      { value: "suffix", label: "Suffix (fast)" },
                      { value: "content", label: "Content (scan)" },
                    ]}
                    onValueChange={(v) => {
                      patchRule(idx, (r) => {
                        if (v === "__inherit__") delete r.detect;
                        else r.detect = v;
                      });
                    }}
                  />
                </div>
                <div class="space-y-1">
                  <span class="text-[10.5px] font-medium text-muted-foreground">Layout</span>
                  <Select
                    value={typeof rule.layout === "string" ? rule.layout : "__inherit__"}
                    options={[
                      { value: "__inherit__", label: "Inherit" },
                      { value: "collapse", label: "Collapse" },
                      { value: "keep_tracks", label: "Keep tracks" },
                      { value: "inside", label: "Inside" },
                    ]}
                    onValueChange={(v) => {
                      patchRule(idx, (r) => {
                        if (v === "__inherit__") delete r.layout;
                        else r.layout = v;
                      });
                    }}
                  />
                </div>
              </div>
              <div class="space-y-1">
                <label for={`rule-${idx}-mkvsuf`} class="text-[10.5px] font-medium text-muted-foreground">
                  Override directory suffixes
                </label>
                <Input
                  id={`rule-${idx}-mkvsuf`}
                  value={Array.isArray(rule.suffixes) ? rule.suffixes.join(", ") : ""}
                  placeholder="Inherit default (e.g. .usm, .pak)"
                  class="h-7 font-mono text-[11px]"
                  oninput={(e) => {
                    const items = e.currentTarget.value
                      .split(",")
                      .map((s) => s.trim())
                      .filter(Boolean);
                    patchRule(idx, (r) => {
                      if (items.length === 0) delete r.suffixes;
                      else r.suffixes = items;
                    });
                  }}
                />
              </div>
            {/if}
          </div>
        {/each}
      {/if}
    </div>
  {/if}
</div>
