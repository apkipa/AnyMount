<script lang="ts">
  import type { Snippet } from "svelte";
  import { Popover as PopoverPrimitive } from "bits-ui";
  import { cn } from "$lib/utils";

  interface Props {
    open?: boolean;
    align?: "start" | "center" | "end";
    side?: "top" | "bottom" | "left" | "right";
    contentClass?: string;
    onOpenChange?: (open: boolean) => void;
    trigger: Snippet<[{ props: Record<string, unknown> }]>;
    children: Snippet;
  }

  let {
    open = $bindable(false),
    align = "start",
    side = "bottom",
    contentClass = "",
    onOpenChange,
    trigger,
    children,
  }: Props = $props();
</script>

<PopoverPrimitive.Root bind:open {onOpenChange}>
  <PopoverPrimitive.Trigger>
    {#snippet child({ props })}
      {@render trigger({ props })}
    {/snippet}
  </PopoverPrimitive.Trigger>
  <PopoverPrimitive.Portal>
    <PopoverPrimitive.Content
      {align}
      {side}
      sideOffset={5}
      class={cn(
        "z-50 rounded-lg border border-border bg-popover text-popover-foreground shadow-lg outline-none",
        contentClass,
      )}
    >
      {@render children()}
    </PopoverPrimitive.Content>
  </PopoverPrimitive.Portal>
</PopoverPrimitive.Root>
