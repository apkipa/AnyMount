<script lang="ts">
  import type { Snippet } from "svelte";
  import { DropdownMenu as Menu } from "bits-ui";
  import { cn } from "$lib/utils";

  interface Props {
    open?: boolean;
    align?: "start" | "center" | "end";
    side?: "top" | "bottom" | "left" | "right";
    contentClass?: string;
    trigger: Snippet<[{ props: Record<string, unknown> }]>;
    children: Snippet;
  }

  let {
    open = $bindable(false),
    align = "end",
    side = "bottom",
    contentClass = "",
    trigger,
    children,
  }: Props = $props();
</script>

<Menu.Root bind:open>
  <Menu.Trigger>
    {#snippet child({ props })}
      {@render trigger({ props })}
    {/snippet}
  </Menu.Trigger>
  <Menu.Portal>
    <Menu.Content
      {align}
      {side}
      sideOffset={4}
      class={cn(
        "z-50 min-w-44 rounded-lg border border-border bg-popover p-1 text-popover-foreground shadow-lg outline-none",
        contentClass,
      )}
    >
      {@render children()}
    </Menu.Content>
  </Menu.Portal>
</Menu.Root>
