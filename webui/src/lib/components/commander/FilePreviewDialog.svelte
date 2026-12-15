<script lang="ts">
  import { Binary, Download, FileText } from "@lucide/svelte";
  import Dialog from "$lib/components/ui/Dialog.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import { api } from "$lib/api";
  import {
    formatBytes,
    formatHexDump,
    isImageFilename,
    isLikelyTextBytes,
  } from "$lib/utils";

  interface Props {
    open?: boolean;
    graph: string;
    node: string;
    path: string;
    filename: string;
    size: number | null;
  }

  let {
    open = $bindable(false),
    graph,
    node,
    path,
    filename,
    size,
  }: Props = $props();

  let loading = $state(false);
  let error = $state<string | null>(null);
  let bytes = $state<Uint8Array | null>(null);
  let totalSize = $state<number | null>(null);
  let showHex = $state(false);

  const isImage = $derived(isImageFilename(filename));
  const isText = $derived(bytes ? isLikelyTextBytes(bytes) : false);
  const textContent = $derived(
    bytes && isText ? new TextDecoder("utf-8", { fatal: false }).decode(bytes) : "",
  );
  const hexContent = $derived(bytes && showHex ? formatHexDump(bytes) : "");
  const downloadHref = $derived(api.downloadUrl(graph, node, path));

  $effect(() => {
    if (!open || !graph || !node || !path) return;
    loading = true;
    error = null;
    bytes = null;
    totalSize = size;
    showHex = false;

    if (isImageFilename(filename)) {
      loading = false;
      return;
    }

    api
      .readSlice(graph, node, path, 0, 128 * 1024)
      .then((res) => {
        bytes = res.bytes;
        totalSize = res.totalSize ?? size;
      })
      .catch((err) => {
        error = err instanceof Error ? err.message : String(err);
      })
      .finally(() => {
        loading = false;
      });
  });
</script>

<Dialog
  bind:open
  title={filename}
  description={`${graph} / ${node} · ${path}${totalSize != null ? ` · ${formatBytes(totalSize)}` : ""}`}
  class="max-w-3xl"
>
  {#if loading}
    <div class="py-12 text-center text-xs text-muted-foreground">Loading preview...</div>
  {:else if error}
    <div class="rounded-lg border border-destructive/40 bg-destructive/10 p-3 text-xs text-destructive">
      {error}
    </div>
  {:else if isImage}
    <div class="flex max-h-[60vh] items-center justify-center overflow-auto rounded-lg border border-border bg-muted/40 p-4">
      <img
        src={downloadHref}
        alt={filename}
        class="max-h-[54vh] max-w-full rounded object-contain"
      />
    </div>
  {:else if bytes}
    <div class="space-y-2">
      <div class="flex items-center justify-between text-xs text-muted-foreground">
        <span>
          {#if totalSize != null && totalSize > bytes.length}
            Previewing first {formatBytes(bytes.length)} of {formatBytes(totalSize)}
          {:else}
            {formatBytes(bytes.length)}
          {/if}
        </span>
        {#if !isText}
          <Button
            variant="outline"
            size="xs"
            onclick={() => (showHex = !showHex)}
          >
            {#if showHex}
              <FileText class="h-3 w-3" />
              Hide Hex
            {:else}
              <Binary class="h-3 w-3" />
              Hex View
            {/if}
          </Button>
        {/if}
      </div>

      {#if isText && !showHex}
        <pre class="max-h-[58vh] overflow-auto rounded-lg border border-border bg-muted/40 p-3 font-mono text-xs leading-relaxed text-foreground whitespace-pre-wrap break-words">{textContent}</pre>
      {:else if showHex}
        <pre class="max-h-[58vh] overflow-auto rounded-lg border border-border bg-muted/40 p-3 font-mono text-[11px] leading-relaxed text-foreground">{hexContent}</pre>
      {:else}
        <div class="flex flex-col items-center justify-center gap-2 rounded-lg border border-dashed border-border bg-muted/30 py-12 text-center">
          <p class="text-xs font-medium text-foreground">Binary file</p>
          <p class="text-[11px] text-muted-foreground">
            Download the file or toggle Hex View to inspect raw bytes.
          </p>
        </div>
      {/if}
    </div>
  {/if}

  {#snippet footer()}
    <Button variant="outline" size="sm" onclick={() => (open = false)}>
      Close
    </Button>
    <a
      href={downloadHref}
      download={filename}
      class="inline-flex h-7 items-center gap-1.5 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground shadow-xs hover:bg-primary/90"
    >
      <Download class="h-3.5 w-3.5" />
      Download
    </a>
  {/snippet}
</Dialog>
