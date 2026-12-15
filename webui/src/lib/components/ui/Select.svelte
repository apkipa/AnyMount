<script lang="ts">
  import { Select as SelectPrimitive } from "bits-ui";
  import { Check, ChevronDown } from "@lucide/svelte";
  import { cn } from "$lib/utils";

  export interface SelectOption {
    value: string;
    label: string;
    disabled?: boolean;
  }

  interface Props {
    value?: string;
    options: SelectOption[];
    placeholder?: string;
    disabled?: boolean;
    class?: string;
    onValueChange?: (value: string) => void;
  }

  let {
    value = $bindable(""),
    options,
    placeholder = "Select...",
    disabled = false,
    class: className = "",
    onValueChange,
  }: Props = $props();

  const selectedLabel = $derived(
    options.find((o) => o.value === value)?.label ?? placeholder,
  );
</script>

<SelectPrimitive.Root
  type="single"
  bind:value
  {disabled}
  {onValueChange}
>
  <SelectPrimitive.Trigger
    class={cn(
      "flex h-8 w-full items-center justify-between gap-2 rounded-md border border-input bg-background px-2.5 text-xs text-foreground shadow-2xs transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 cursor-pointer",
      className,
    )}
  >
    <span class={cn("truncate", !options.some((o) => o.value === value) && "text-muted-foreground")}>
      {selectedLabel}
    </span>
    <ChevronDown class="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
  </SelectPrimitive.Trigger>
  <SelectPrimitive.Portal>
    <SelectPrimitive.Content
      sideOffset={4}
      class="z-50 min-w-[var(--bits-select-anchor-width)] max-h-64 overflow-y-auto rounded-md border border-border bg-popover p-1 text-popover-foreground shadow-md"
    >
      <SelectPrimitive.Viewport>
        {#each options as opt (opt.value)}
          <SelectPrimitive.Item
            value={opt.value}
            label={opt.label}
            disabled={opt.disabled}
            class="relative flex w-full cursor-pointer select-none items-center rounded-sm py-1.5 pl-7 pr-2 text-xs outline-none data-[highlighted]:bg-accent data-[highlighted]:text-accent-foreground data-[disabled]:pointer-events-none data-[disabled]:opacity-50"
          >
            {#snippet children({ selected })}
              <span class="absolute left-2 flex h-3.5 w-3.5 items-center justify-center">
                {#if selected}
                  <Check class="h-3.5 w-3.5" />
                {/if}
              </span>
              <span class="truncate">{opt.label}</span>
            {/snippet}
          </SelectPrimitive.Item>
        {/each}
      </SelectPrimitive.Viewport>
    </SelectPrimitive.Content>
  </SelectPrimitive.Portal>
</SelectPrimitive.Root>
