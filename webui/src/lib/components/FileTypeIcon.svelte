<script lang="ts">
  import {
    File as FileIcon,
    FileArchive,
    FileAudio,
    FileCode2,
    FileImage,
    FileText,
    FileVideo,
    Folder,
  } from "@lucide/svelte";
  import { cn } from "$lib/utils";

  interface Props {
    name: string;
    isDir: boolean;
    class?: string;
  }

  let { name, isDir, class: className = "h-3.5 w-3.5" }: Props = $props();

  const ext = $derived.by(() => {
    const idx = name.lastIndexOf(".");
    return idx > 0 ? name.slice(idx + 1).toLowerCase() : "";
  });

  const cls = $derived(cn("shrink-0", className));
</script>

{#if isDir}
  <Folder class={cn(cls, "text-amber-500")} />
{:else if ["zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "pak", "iso"].includes(ext)}
  <FileArchive class={cn(cls, "text-indigo-500 dark:text-indigo-400")} />
{:else if ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "avif"].includes(ext)}
  <FileImage class={cn(cls, "text-emerald-500 dark:text-emerald-400")} />
{:else if ["toml", "json", "yaml", "yml", "xml", "rs", "ts", "js", "svelte", "rhai", "py", "c", "cpp", "h", "html", "css", "sh", "ps1", "bat"].includes(ext)}
  <FileCode2 class={cn(cls, "text-sky-500 dark:text-sky-400")} />
{:else if ["md", "txt", "log", "csv", "ini", "cfg", "conf"].includes(ext)}
  <FileText class={cn(cls, "text-muted-foreground")} />
{:else if ["mp3", "wav", "ogg", "flac", "aac", "m4a"].includes(ext)}
  <FileAudio class={cn(cls, "text-violet-500 dark:text-violet-400")} />
{:else if ["mp4", "mkv", "webm", "avi", "mov"].includes(ext)}
  <FileVideo class={cn(cls, "text-rose-500 dark:text-rose-400")} />
{:else}
  <FileIcon class={cn(cls, "text-muted-foreground")} />
{/if}
