<script lang="ts">
  import type { HTMLInputAttributes } from "svelte/elements";
  import { cn } from "$lib/utils";

  type Props = HTMLInputAttributes & {
    value?: string | number;
    el?: HTMLInputElement | null;
  };

  let {
    value = $bindable(""),
    el = $bindable(null),
    class: className = "",
    ...rest
  }: Props = $props();
</script>

<input
  bind:this={el}
  bind:value
  class={cn(
    "flex h-8 w-full rounded-md border border-input bg-background px-2.5 text-xs text-foreground shadow-2xs transition-colors placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50",
    className,
  )}
  {...rest}
/>
