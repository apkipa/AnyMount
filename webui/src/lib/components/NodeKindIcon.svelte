<script lang="ts">
  import {
    Archive,
    Box,
    Clock,
    CornerDownRight,
    Cpu,
    Database,
    FileCode2,
    Film,
    Filter,
    FolderOpen,
    FolderTree,
    Globe,
    HardDrive,
    KeyRound,
    Layers,
    Scissors,
    Shield,
    SlidersHorizontal,
    Sparkles,
    Zap,
  } from "@lucide/svelte";
  import { cn } from "$lib/utils";

  interface Props {
    kind: string;
    class?: string;
    colored?: boolean;
  }

  let { kind, class: className = "h-3.5 w-3.5", colored = false }: Props = $props();

  const tone = $derived.by(() => {
    if (!colored) return "";
    if (kind === "local" || kind === "memfs") {
      return "text-emerald-600 dark:text-emerald-400";
    }
    if (kind === "subgraph") {
      return "text-violet-600 dark:text-violet-400";
    }
    if (kind === "webdav" || kind === "dokany" || kind === "fuse") {
      return "text-amber-600 dark:text-amber-400";
    }
    return "text-indigo-600 dark:text-indigo-400";
  });

  const cls = $derived(cn("shrink-0", tone, className));
</script>

{#if kind === "local"}
  <FolderOpen class={cls} />
{:else if kind === "memfs"}
  <Database class={cls} />
{:else if kind === "unpack"}
  <Archive class={cls} />
{:else if kind === "unpack_script"}
  <FileCode2 class={cls} />
{:else if kind === "wasm"}
  <Cpu class={cls} />
{:else if kind === "mux_mkv"}
  <Film class={cls} />
{:else if kind === "overlay"}
  <Layers class={cls} />
{:else if kind === "combine"}
  <FolderTree class={cls} />
{:else if kind === "filter"}
  <Filter class={cls} />
{:else if kind === "block_cache"}
  <Zap class={cls} />
{:else if kind === "meta_cache"}
  <Clock class={cls} />
{:else if kind === "xor"}
  <KeyRound class={cls} />
{:else if kind === "sub_tree"}
  <CornerDownRight class={cls} />
{:else if kind === "sub_range"}
  <Scissors class={cls} />
{:else if kind === "name_sanitizer"}
  <Sparkles class={cls} />
{:else if kind === "read_only"}
  <Shield class={cls} />
{:else if kind === "subgraph"}
  <Box class={cls} />
{:else if kind === "webdav"}
  <Globe class={cls} />
{:else if kind === "dokany" || kind === "fuse"}
  <HardDrive class={cls} />
{:else}
  <SlidersHorizontal class={cls} />
{/if}
