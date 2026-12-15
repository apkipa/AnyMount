<script lang="ts">
  import type { Snippet } from "svelte";
  import { Dialog as DialogPrimitive } from "bits-ui";
  import { X } from "@lucide/svelte";
  import { cn } from "$lib/utils";

  interface Props {
    open?: boolean;
    title: string;
    description?: string;
    class?: string;
    onOpenChange?: (open: boolean) => void;
    children?: Snippet;
    footer?: Snippet;
  }

  let {
    open = $bindable(false),
    title,
    description,
    class: className = "",
    onOpenChange,
    children,
    footer,
  }: Props = $props();
</script>

<DialogPrimitive.Root bind:open {onOpenChange}>
  <DialogPrimitive.Portal>
    <DialogPrimitive.Overlay
      class="fixed inset-0 z-50 bg-black/50 backdrop-blur-[1px]"
    />
    <DialogPrimitive.Content
      class={cn(
        "fixed left-1/2 top-1/2 z-50 flex max-h-[85vh] w-full max-w-lg -translate-x-1/2 -translate-y-1/2 flex-col rounded-xl border border-border bg-card text-card-foreground shadow-2xl outline-none",
        className,
      )}
    >
      <div class="flex items-start justify-between gap-4 border-b border-border px-5 py-3.5">
        <div class="min-w-0">
          <DialogPrimitive.Title class="text-sm font-semibold leading-tight">
            {title}
          </DialogPrimitive.Title>
          {#if description}
            <DialogPrimitive.Description class="mt-0.5 text-xs text-muted-foreground">
              {description}
            </DialogPrimitive.Description>
          {/if}
        </div>
        <DialogPrimitive.Close
          class="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground cursor-pointer"
          aria-label="Close"
        >
          <X class="h-4 w-4" />
        </DialogPrimitive.Close>
      </div>
      <div class="min-h-0 flex-1 overflow-y-auto px-5 py-4">
        {@render children?.()}
      </div>
      {#if footer}
        <div class="flex items-center justify-end gap-2 border-t border-border px-5 py-3">
          {@render footer()}
        </div>
      {/if}
    </DialogPrimitive.Content>
  </DialogPrimitive.Portal>
</DialogPrimitive.Root>
