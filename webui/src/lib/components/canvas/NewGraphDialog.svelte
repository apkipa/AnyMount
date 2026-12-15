<script lang="ts">
  import { FileUp, Layers, Package, Folder, Sparkles } from "@lucide/svelte";
  import Dialog from "$lib/components/ui/Dialog.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Input from "$lib/components/ui/Input.svelte";
  import { GRAPH_TEMPLATES } from "$lib/templates";
  import { cn } from "$lib/utils";

  interface Props {
    open?: boolean;
    existingNames: string[];
    onCreate: (name: string, toml: string) => Promise<void>;
  }

  let { open = $bindable(false), existingNames, onCreate }: Props = $props();

  let name = $state("");
  let selectedTemplate = $state(GRAPH_TEMPLATES[0].id);
  let importedToml = $state<string | null>(null);
  let importedFilename = $state<string | null>(null);
  let error = $state<string | null>(null);
  let busy = $state(false);
  let fileInput: HTMLInputElement | null = $state(null);

  $effect(() => {
    if (open) {
      name = suggestName();
      selectedTemplate = GRAPH_TEMPLATES[0].id;
      importedToml = null;
      importedFilename = null;
      error = null;
    }
  });

  function suggestName(): string {
    const set = new Set(existingNames);
    if (!set.has("my-graph")) return "my-graph";
    for (let i = 2; i < 999; i++) {
      if (!set.has(`my-graph-${i}`)) return `my-graph-${i}`;
    }
    return `graph-${Date.now()}`;
  }

  async function handleImportFile(e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    try {
      const text = await file.text();
      importedToml = text;
      importedFilename = file.name;
      const stem = file.name.replace(/\.toml$/i, "").replace(/[^a-zA-Z0-9._-]/g, "-");
      if (stem && !stem.startsWith(".")) {
        name = stem.slice(0, 64);
      }
      error = null;
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      input.value = "";
    }
  }

  async function submit() {
    const trimmed = name.trim();
    if (!trimmed) {
      error = "Please enter a graph name.";
      return;
    }
    if (!/^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$/.test(trimmed)) {
      error = "Use letters, numbers, '-', '_', or '.' (cannot start with '.').";
      return;
    }
    if (existingNames.includes(trimmed)) {
      error = `Graph '${trimmed}' already exists.`;
      return;
    }
    const toml =
      importedToml ??
      GRAPH_TEMPLATES.find((t) => t.id === selectedTemplate)?.toml ??
      GRAPH_TEMPLATES[0].toml;

    busy = true;
    error = null;
    try {
      await onCreate(trimmed, toml);
      open = false;
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }
</script>

<Dialog
  bind:open
  title="New Graph"
  description="Create a new .toml graph from a starter template or import an existing file."
>
  <div class="space-y-4">
    <div class="space-y-1.5">
      <label for="new-graph-name" class="text-xs font-medium text-foreground">Graph name</label>
      <Input
        id="new-graph-name"
        bind:value={name}
        placeholder="my-vault"
        onkeydown={(e) => e.key === "Enter" && submit()}
      />
    </div>

    <div class="space-y-2">
      <div class="flex items-center justify-between">
        <span class="text-xs font-medium text-foreground">Starter</span>
        <button
          type="button"
          onclick={() => fileInput?.click()}
          class="inline-flex items-center gap-1 text-xs font-medium text-primary hover:underline cursor-pointer"
        >
          <FileUp class="h-3.5 w-3.5" />
          Import .toml
        </button>
        <input
          bind:this={fileInput}
          type="file"
          accept=".toml,text/plain"
          class="hidden"
          onchange={handleImportFile}
        />
      </div>

      {#if importedToml}
        <div class="flex items-center justify-between rounded-lg border border-primary/40 bg-primary/5 px-3 py-2 text-xs">
          <span class="truncate font-mono">Imported: {importedFilename}</span>
          <button
            type="button"
            onclick={() => {
              importedToml = null;
              importedFilename = null;
            }}
            class="ml-2 text-muted-foreground hover:text-foreground cursor-pointer"
          >
            Clear
          </button>
        </div>
      {:else}
        <div class="grid grid-cols-2 gap-2">
          {#each GRAPH_TEMPLATES as tpl (tpl.id)}
            <button
              type="button"
              onclick={() => (selectedTemplate = tpl.id)}
              class={cn(
                "flex flex-col items-start rounded-lg border p-3 text-left transition-colors cursor-pointer",
                selectedTemplate === tpl.id
                  ? "border-primary bg-primary/5 ring-1 ring-primary/30"
                  : "border-border hover:bg-accent/60",
              )}
            >
              <div class="flex items-center gap-1.5 text-xs font-semibold text-foreground">
                {#if tpl.id === "basic"}
                  <Folder class="h-3.5 w-3.5 text-emerald-500" />
                {:else if tpl.id === "archive"}
                  <Package class="h-3.5 w-3.5 text-indigo-500" />
                {:else if tpl.id === "overlay"}
                  <Layers class="h-3.5 w-3.5 text-amber-500" />
                {:else}
                  <Sparkles class="h-3.5 w-3.5 text-muted-foreground" />
                {/if}
                {tpl.label}
              </div>
              <p class="mt-1 text-[11px] leading-snug text-muted-foreground">
                {tpl.description}
              </p>
            </button>
          {/each}
        </div>
      {/if}
    </div>

    {#if error}
      <div class="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive">
        {error}
      </div>
    {/if}
  </div>

  {#snippet footer()}
    <Button variant="outline" size="sm" onclick={() => (open = false)} disabled={busy}>
      Cancel
    </Button>
    <Button size="sm" onclick={submit} disabled={busy}>
      {busy ? "Creating..." : "Create"}
    </Button>
  {/snippet}
</Dialog>
