<script lang="ts">
  import { AlertDialog as AlertDialogPrimitive } from "bits-ui";
  import Button from "./Button.svelte";

  interface Props {
    open?: boolean;
    title: string;
    description: string;
    confirmLabel?: string;
    cancelLabel?: string;
    destructive?: boolean;
    busy?: boolean;
    onOpenChange?: (open: boolean) => void;
    onConfirm: () => void | Promise<void>;
  }

  let {
    open = $bindable(false),
    title,
    description,
    confirmLabel = "Confirm",
    cancelLabel = "Cancel",
    destructive = false,
    busy = false,
    onOpenChange,
    onConfirm,
  }: Props = $props();

  function setOpen(next: boolean) {
    open = next;
    onOpenChange?.(next);
  }

  async function handleConfirm() {
    await onConfirm();
    setOpen(false);
  }
</script>

<AlertDialogPrimitive.Root bind:open onOpenChange={(next) => onOpenChange?.(next)}>
  <AlertDialogPrimitive.Portal>
    <AlertDialogPrimitive.Overlay
      class="fixed inset-0 z-50 bg-black/50 backdrop-blur-[1px]"
    />
    <AlertDialogPrimitive.Content
      class="fixed left-1/2 top-1/2 z-50 w-full max-w-md -translate-x-1/2 -translate-y-1/2 rounded-xl border border-border bg-card p-5 text-card-foreground shadow-2xl outline-none"
    >
      <AlertDialogPrimitive.Title class="text-sm font-semibold">
        {title}
      </AlertDialogPrimitive.Title>
      <AlertDialogPrimitive.Description class="mt-1.5 text-xs leading-relaxed text-muted-foreground">
        {description}
      </AlertDialogPrimitive.Description>
      <div class="mt-5 flex items-center justify-end gap-2">
        <Button variant="outline" size="sm" onclick={() => setOpen(false)} disabled={busy}>
          {cancelLabel}
        </Button>
        <Button
          variant={destructive ? "destructive" : "default"}
          size="sm"
          onclick={handleConfirm}
          disabled={busy}
        >
          {confirmLabel}
        </Button>
      </div>
    </AlertDialogPrimitive.Content>
  </AlertDialogPrimitive.Portal>
</AlertDialogPrimitive.Root>
