<script lang="ts">
  import { toast } from "svelte-sonner";
  import { Check, Copy, Monitor, Moon, Power, Sun } from "@lucide/svelte";
  import Dialog from "$lib/components/ui/Dialog.svelte";
  import AlertDialog from "$lib/components/ui/AlertDialog.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import Badge from "$lib/components/ui/Badge.svelte";
  import { api, type HealthResponse } from "$lib/api";
  import { cn, copyToClipboard } from "$lib/utils";

  export type ThemePref = "system" | "light" | "dark";

  interface Props {
    open?: boolean;
    theme: ThemePref;
    health: HealthResponse | null;
    onThemeChange: (next: ThemePref) => void;
    onDaemonStopped: () => void;
  }

  let {
    open = $bindable(false),
    theme,
    health,
    onThemeChange,
    onDaemonStopped,
  }: Props = $props();

  let copiedPath = $state(false);
  let stopConfirmOpen = $state(false);
  let stopping = $state(false);

  async function copyHome() {
    if (!health?.home_dir) return;
    if (await copyToClipboard(health.home_dir)) {
      copiedPath = true;
      toast.success("Copied data directory path");
      setTimeout(() => (copiedPath = false), 1400);
    }
  }

  async function stopDaemon() {
    stopping = true;
    try {
      await api.shutdown();
      open = false;
      onDaemonStopped();
      toast.info("AnyMount background service stopped");
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err));
    } finally {
      stopping = false;
    }
  }
</script>

<Dialog bind:open title="Settings" description="Appearance, data directory, and service controls.">
  <div class="space-y-5">
    <!-- Theme -->
    <div class="space-y-2">
      <span class="text-xs font-medium text-foreground">Appearance</span>
      <div class="grid grid-cols-3 gap-2">
        {#each [["system", "System", Monitor], ["light", "Light", Sun], ["dark", "Dark", Moon]] as const as [val, label, Icon]}
          <button
            type="button"
            onclick={() => onThemeChange(val)}
            class={cn(
              "flex items-center justify-center gap-1.5 rounded-lg border py-2 text-xs font-medium transition-colors cursor-pointer",
              theme === val
                ? "border-primary bg-primary/8 text-foreground"
                : "border-border text-muted-foreground hover:bg-accent hover:text-foreground",
            )}
          >
            <Icon class="h-3.5 w-3.5" />
            {label}
          </button>
        {/each}
      </div>
    </div>

    <div class="h-px bg-border"></div>

    <!-- Data Directory & Version -->
    {#if health}
      <div class="space-y-3 text-xs">
        <div class="space-y-1.5">
          <div class="flex items-center justify-between">
            <span class="font-medium text-foreground">Data directory</span>
            <Badge variant="outline" class="capitalize">{health.home_mode}</Badge>
          </div>
          <div class="flex items-center gap-1.5">
            <code class="min-w-0 flex-1 truncate rounded-md border border-border bg-muted/50 px-2.5 py-1.5 text-[11px]">
              {health.home_dir}
            </code>
            <Button variant="outline" size="icon" onclick={copyHome} title="Copy path">
              {#if copiedPath}
                <Check class="h-3.5 w-3.5 text-emerald-500" />
              {:else}
                <Copy class="h-3.5 w-3.5" />
              {/if}
            </Button>
          </div>
        </div>

        <div class="grid grid-cols-2 gap-3 rounded-lg border border-border bg-muted/30 p-3">
          <div>
            <div class="text-[11px] text-muted-foreground">Version</div>
            <div class="mt-0.5 font-mono font-medium text-foreground">v{health.version}</div>
          </div>
          <div>
            <div class="text-[11px] text-muted-foreground">Service address</div>
            <div class="mt-0.5 font-mono font-medium text-foreground">{health.addr}</div>
          </div>
        </div>

        <div class="space-y-1.5">
          <span class="font-medium text-foreground">Available mount drivers & formats</span>
          <div class="flex flex-wrap gap-1.5">
            {#each health.features as feat (feat)}
              <Badge variant="secondary">{feat}</Badge>
            {/each}
          </div>
        </div>
      </div>

      <div class="h-px bg-border"></div>

      <!-- Service Shutdown -->
      <div class="flex items-center justify-between gap-4">
        <div>
          <div class="text-xs font-medium text-foreground">Stop background service</div>
          <p class="mt-0.5 text-[11px] text-muted-foreground">
            Cleanly unmounts all active mounts and exits the local AnyMount daemon.
          </p>
        </div>
        <Button
          variant="destructive"
          size="sm"
          onclick={() => (stopConfirmOpen = true)}
        >
          <Power class="h-3.5 w-3.5" />
          Stop
        </Button>
      </div>
    {/if}
  </div>
</Dialog>

<AlertDialog
  bind:open={stopConfirmOpen}
  title="Stop AnyMount background service?"
  description="All currently mounted drives and WebDAV endpoints will be cleanly unmounted and this WebUI will disconnect until you run AnyMount again."
  confirmLabel="Stop Service"
  destructive
  busy={stopping}
  onConfirm={stopDaemon}
/>
