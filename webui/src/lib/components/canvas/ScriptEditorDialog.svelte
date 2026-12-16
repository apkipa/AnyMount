<script lang="ts">
  import { untrack } from "svelte";
  import { Dialog as DialogPrimitive } from "bits-ui";
  import { Compartment, EditorState } from "@codemirror/state";
  import { EditorView } from "@codemirror/view";
  import { StreamLanguage } from "@codemirror/language";
  import { rust as rustMode } from "@codemirror/legacy-modes/mode/rust";
  import { BookOpen, CopyPlus, Save, X } from "@lucide/svelte";
  import { toast } from "svelte-sonner";
  import Button from "$lib/components/ui/Button.svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import { api } from "$lib/api";
  import {
    createBaseCodeMirrorExtensions,
    makeCodeMirrorTheme,
  } from "$lib/codemirror";

  interface Props {
    open?: boolean;
    title: string;
    subtitle?: string;
    value: string;
    readonly?: boolean;
    dark?: boolean;
    apiReference?: string;
    scriptsDir?: string;
    defaultSuffix?: string;
    onApply?: (next: string) => void;
    onFork?: (source: string) => void;
    onPresetSaved?: (id: string) => void | Promise<void>;
  }

  let {
    open = $bindable(false),
    title,
    subtitle = "",
    value,
    readonly = false,
    dark = false,
    apiReference = "",
    scriptsDir = "",
    defaultSuffix = "",
    onApply,
    onFork,
    onPresetSaved,
  }: Props = $props();

  let draft = $state("");
  let showApiHelp = $state(true);
  let savePresetOpen = $state(false);
  let presetId = $state("");
  let savingPreset = $state(false);
  let hostEl: HTMLDivElement | null = $state(null);
  let view: EditorView | null = null;
  const themeCompartment = new Compartment();
  const EDITOR_THEME_OPTS = { fontSize: "12.5px" };

  function destroyView() {
    view?.destroy();
    view = null;
  }

  function mountEditor(
    el: HTMLDivElement,
    initialDoc: string,
    isReadonly: boolean,
    isDark: boolean,
  ) {
    destroyView();
    const state = EditorState.create({
      doc: initialDoc,
      extensions: createBaseCodeMirrorExtensions({
        language: StreamLanguage.define(rustMode),
        readonly: isReadonly,
        dark: isDark,
        themeCompartment,
        themeOpts: EDITOR_THEME_OPTS,
        onSave: () => {
          if (!isReadonly) handleApply();
        },
        onDocChange: (next) => {
          draft = next;
        },
      }),
    });
    view = new EditorView({ state, parent: el });
  }

  $effect(() => {
    if (open) {
      draft = value;
      savePresetOpen = false;
    }
  });

  $effect(() => {
    if (!open || !hostEl) return;
    mountEditor(hostEl, value, readonly, untrack(() => dark));
    return () => destroyView();
  });

  $effect(() => {
    const isDark = dark;
    if (!view) return;
    view.dispatch({
      effects: themeCompartment.reconfigure(
        makeCodeMirrorTheme(isDark, EDITOR_THEME_OPTS),
      ),
    });
  });

  function rewritePresetIdHeader(
    source: string,
    cleanId: string,
    fallbackSuffix: string,
  ): string {
    const eol = source.includes("\r\n") ? "\r\n" : "\n";
    const lines = source.split(/\r?\n/);
    let headerEnd = 0;
    let hasHeaderComments = false;
    while (headerEnd < lines.length) {
      const trimmed = lines[headerEnd].trim();
      if (trimmed.startsWith("//!")) {
        hasHeaderComments = true;
        headerEnd += 1;
      } else if (trimmed === "") {
        headerEnd += 1;
      } else {
        break;
      }
    }
    if (!hasHeaderComments) {
      const sufLine = fallbackSuffix ? `//! @suffix ${fallbackSuffix}${eol}` : "";
      return `//! @id ${cleanId}${eol}//! @name ${cleanId}${eol}${sufLine}${eol}${source}`;
    }
    let replacedId = false;
    const headerLines: string[] = [];
    for (let i = 0; i < headerEnd; i++) {
      const line = lines[i];
      if (/^\s*\/\/!\s*@id(?:\s+.*)?$/.test(line)) {
        if (!replacedId) {
          headerLines.push(`//! @id ${cleanId}`);
          replacedId = true;
        }
      } else {
        headerLines.push(line);
      }
    }
    if (!replacedId) {
      const firstCommentIdx = headerLines.findIndex((l) => l.trim().startsWith("//!"));
      headerLines.splice(Math.max(0, firstCommentIdx), 0, `//! @id ${cleanId}`);
    }
    return [...headerLines, ...lines.slice(headerEnd)].join(eol);
  }

  function handleApply() {
    onApply?.(draft);
    open = false;
  }

  function handleFork() {
    onFork?.(draft);
    open = false;
  }

  async function handleSavePreset() {
    const cleanId = presetId.trim().toLowerCase();
    if (!cleanId) {
      toast.error("Enter a preset ID (lowercase a-z, 0-9, '_' or '-')");
      return;
    }
    const body = rewritePresetIdHeader(draft, cleanId, defaultSuffix);
    savingPreset = true;
    try {
      const saved = await api.saveScript(cleanId, body);
      toast.success(`Saved preset '${saved.id}' to ${scriptsDir || "<home>/scripts"}`);
      savePresetOpen = false;
      presetId = "";
      await onPresetSaved?.(saved.id);
      open = false;
    } catch (e) {
      toast.error(String(e));
    } finally {
      savingPreset = false;
    }
  }
</script>

<DialogPrimitive.Root bind:open>
  <DialogPrimitive.Portal>
    <DialogPrimitive.Overlay class="fixed inset-0 z-50 bg-black/55 backdrop-blur-[1px]" />
    <DialogPrimitive.Content
      class="fixed left-1/2 top-1/2 z-50 flex h-[82vh] w-[92vw] max-w-5xl -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-xl border border-border bg-card text-card-foreground shadow-2xl outline-none"
    >
      <!-- Header -->
      <div class="flex items-center justify-between gap-3 border-b border-border px-4 py-3">
        <div class="min-w-0">
          <DialogPrimitive.Title class="truncate text-sm font-semibold leading-tight">
            {title}
          </DialogPrimitive.Title>
          {#if subtitle}
            <DialogPrimitive.Description class="mt-0.5 truncate text-xs text-muted-foreground">
              {subtitle}
            </DialogPrimitive.Description>
          {/if}
        </div>
        <div class="flex items-center gap-1.5">
          {#if apiReference}
            <Button
              size="sm"
              variant={showApiHelp ? "secondary" : "outline"}
              onclick={() => (showApiHelp = !showApiHelp)}
            >
              <BookOpen class="h-3.5 w-3.5" />
              API Reference
            </Button>
          {/if}
          <DialogPrimitive.Close
            class="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground cursor-pointer"
            aria-label="Close"
          >
            <X class="h-4 w-4" />
          </DialogPrimitive.Close>
        </div>
      </div>

      <!-- Optional Save-as-Preset Bar -->
      {#if savePresetOpen && !readonly}
        <div class="flex flex-wrap items-center gap-2 border-b border-border bg-muted/40 px-4 py-2 text-xs">
          <span class="font-medium text-foreground">Save preset ID:</span>
          <Input
            bind:value={presetId}
            placeholder="my_game_pak"
            class="h-7 w-44 font-mono text-xs"
            onkeydown={(e) => {
              if (e.key === "Enter") handleSavePreset();
            }}
          />
          <Button size="sm" variant="default" onclick={handleSavePreset} disabled={savingPreset}>
            <Save class="h-3.5 w-3.5" />
            {savingPreset ? "Saving..." : "Save to scripts/"}
          </Button>
          <Button size="sm" variant="ghost" onclick={() => (savePresetOpen = false)}>
            Cancel
          </Button>
          <span class="text-[11px] text-muted-foreground">
            Saved as <code class="font-mono">{scriptsDir ? `${scriptsDir}/${presetId || "<id>"}.rhai` : "<home>/scripts/<id>.rhai"}</code>
          </span>
        </div>
      {/if}

      <!-- Main split: CodeMirror + optional API Quick Reference -->
      <div class="flex min-h-0 flex-1 overflow-hidden">
        <div class="min-w-0 flex-1 bg-background" bind:this={hostEl}></div>
        {#if showApiHelp && apiReference}
          <aside class="w-80 shrink-0 overflow-y-auto border-l border-border bg-muted/25 p-3.5">
            <div class="mb-2 flex items-center justify-between">
              <span class="text-[11px] font-semibold uppercase tracking-wide text-muted-foreground">
                Rhai Script API
              </span>
              <span class="text-[10px] text-muted-foreground">Cold-path TOC</span>
            </div>
            <pre class="whitespace-pre-wrap break-words font-mono text-[10.5px] leading-relaxed text-foreground/90">{apiReference}</pre>
          </aside>
        {/if}
      </div>

      <!-- Footer -->
      <div class="flex items-center justify-between gap-2 border-t border-border px-4 py-2.5">
        <div class="flex items-center gap-2 text-[11px] text-muted-foreground">
          {#if readonly}
            <span>
              {onFork
                ? "Read-only preset preview — fork to customize inline."
                : "Read-only Rhai API reference & example skeleton."}
            </span>
          {:else}
            <span>Ctrl+S to apply · Ctrl+F to search · Tab to indent</span>
          {/if}
        </div>
        <div class="flex items-center gap-2">
          {#if readonly}
            <Button size="sm" variant="outline" onclick={() => (open = false)}>Close</Button>
            {#if onFork}
              <Button size="sm" variant="default" onclick={handleFork}>
                <CopyPlus class="h-3.5 w-3.5" />
                Fork to Inline Script
              </Button>
            {/if}
          {:else}
            <Button
              size="sm"
              variant="outline"
              onclick={() => (savePresetOpen = !savePresetOpen)}
            >
              <Save class="h-3.5 w-3.5" />
              Save as Preset
            </Button>
            <Button size="sm" variant="outline" onclick={() => (open = false)}>Cancel</Button>
            <Button size="sm" variant="default" onclick={handleApply}>Apply Script</Button>
          {/if}
        </div>
      </div>
    </DialogPrimitive.Content>
  </DialogPrimitive.Portal>
</DialogPrimitive.Root>
