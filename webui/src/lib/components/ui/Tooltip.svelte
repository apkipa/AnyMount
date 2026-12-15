<script lang="ts">
  import type { Snippet } from "svelte";
  import { Tooltip as TooltipPrimitive } from "bits-ui";

  interface Props {
    text: string;
    side?: "top" | "bottom" | "left" | "right";
    children: Snippet;
  }

  let { text, side = "right", children }: Props = $props();
</script>

<TooltipPrimitive.Root delayDuration={250}>
  <TooltipPrimitive.Trigger>
    {#snippet child({ props })}
      <span {...props} class="inline-flex">
        {@render children()}
      </span>
    {/snippet}
  </TooltipPrimitive.Trigger>
  <TooltipPrimitive.Portal>
    <TooltipPrimitive.Content
      {side}
      sideOffset={6}
      class="z-50 rounded-md border border-border bg-popover px-2 py-1 text-[11px] font-medium text-popover-foreground shadow-md"
    >
      {text}
    </TooltipPrimitive.Content>
  </TooltipPrimitive.Portal>
</TooltipPrimitive.Root>
