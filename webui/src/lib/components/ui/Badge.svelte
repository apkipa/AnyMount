<script lang="ts">
  import type { Snippet } from "svelte";
  import { tv, type VariantProps } from "tailwind-variants";
  import { cn } from "$lib/utils";

  const badgeVariants = tv({
    base: "inline-flex items-center gap-1 rounded-md border px-1.5 py-0.5 text-[11px] font-medium leading-none whitespace-nowrap",
    variants: {
      variant: {
        default: "border-transparent bg-primary text-primary-foreground",
        secondary: "border-transparent bg-secondary text-secondary-foreground",
        outline: "border-border text-foreground",
        success: "border-emerald-500/30 bg-emerald-500/12 text-emerald-700 dark:text-emerald-400",
        warning: "border-amber-500/30 bg-amber-500/12 text-amber-700 dark:text-amber-400",
        destructive: "border-destructive/30 bg-destructive/12 text-destructive",
      },
    },
    defaultVariants: {
      variant: "secondary",
    },
  });

  type Props = VariantProps<typeof badgeVariants> & {
    class?: string;
    children?: Snippet;
  };

  let { variant = "secondary", class: className = "", children }: Props = $props();
</script>

<span class={cn(badgeVariants({ variant }), className)}>
  {@render children?.()}
</span>
