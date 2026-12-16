<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { Tooltip as TooltipPrimitive } from "bits-ui";
  import { Toaster } from "svelte-sonner";
  import {
    FolderOpen,
    RefreshCw,
    Settings,
    Terminal,
    WifiOff,
    Workflow,
  } from "@lucide/svelte";
  import Tooltip from "$lib/components/ui/Tooltip.svelte";
  import Button from "$lib/components/ui/Button.svelte";
  import CanvasWorkspace from "$lib/components/canvas/CanvasWorkspace.svelte";
  import CommanderWorkspace from "$lib/components/commander/CommanderWorkspace.svelte";
  import LogsDrawer from "$lib/components/LogsDrawer.svelte";
  import SettingsDialog, { type ThemePref } from "$lib/components/SettingsDialog.svelte";
  import { api, type GraphSummary, type HealthResponse, type LogEntry } from "$lib/api";
  import { applyBackendSchema } from "$lib/schema";
  import { cn } from "$lib/utils";

  type Workspace = "canvas" | "commander";

  let workspace = $state<Workspace>("canvas");
  let graphs = $state<GraphSummary[]>([]);
  let health = $state<HealthResponse | null>(null);
  let logs = $state<LogEntry[]>([]);
  let logsOpen = $state(false);
  let logsPaused = $state(false);
  let unreadErrors = $state(0);
  let unreadWarns = $state(0);
  let settingsOpen = $state(false);
  let disconnected = $state(false);
  let activeGraphName = $state<string | null>(null);

  let theme = $state<ThemePref>("system");
  let systemDark = $state(false);
  const isDark = $derived(theme === "dark" || (theme === "system" && systemDark));

  let canvasRef = $state<{ syncExternalState: () => Promise<void> } | null>(null);
  let commanderRef = $state<{
    focusTarget: (graphName: string, nodeId: string, upstreamId: string | null) => void;
  } | null>(null);

  let pageHidden = $state(typeof document !== "undefined" ? document.hidden : false);
  let eventSource: EventSource | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let bgSleepTimer: ReturnType<typeof setTimeout> | null = null;
  const BG_SLEEP_GRACE_MS = 15_000;

  function applyTheme(pref: ThemePref) {
    theme = pref;
    try {
      localStorage.setItem("anymount-theme", pref);
    } catch {
      // ignore
    }
  }

  $effect(() => {
    document.documentElement.classList.toggle("dark", isDark);
  });

  async function refreshAll() {
    try {
      const [h, list, schema] = await Promise.all([
        api.health(),
        api.listGraphs(),
        api.schema(),
      ]);
      applyBackendSchema(schema);
      health = h;
      graphs = list;
      disconnected = false;
    } catch {
      disconnected = true;
    }
  }

  async function refreshGraphsOnly() {
    try {
      const [list, schema] = await Promise.all([api.listGraphs(), api.schema()]);
      applyBackendSchema(schema);
      graphs = list;
      disconnected = false;
    } catch {
      disconnected = true;
    }
  }

  function clearTimers() {
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    if (bgSleepTimer) {
      clearTimeout(bgSleepTimer);
      bgSleepTimer = null;
    }
  }

  function closeSse() {
    eventSource?.close();
    eventSource = null;
  }

  function connectSse() {
    if (document.hidden) return;
    closeSse();
    const es = new EventSource("/api/v1/events");
    eventSource = es;

    es.addEventListener("connected", async () => {
      disconnected = false;
      await refreshAll();
      await canvasRef?.syncExternalState();
    });

    es.addEventListener("state", async () => {
      await refreshGraphsOnly();
      await canvasRef?.syncExternalState();
    });

    es.addEventListener("log", (ev: MessageEvent) => {
      if (logsPaused) return;
      try {
        const entry = JSON.parse(ev.data) as LogEntry;
        logs = [...logs.slice(-499), entry];
        if (!logsOpen) {
          const lv = entry.level.toUpperCase();
          if (lv === "ERROR") unreadErrors += 1;
          else if (lv === "WARN") unreadWarns += 1;
        }
      } catch {
        // ignore malformed frame
      }
    });

    es.onerror = () => {
      disconnected = true;
      closeSse();
      if (reconnectTimer) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      // Pause reconnect loop while tab is hidden; visibilitychange resumes immediately.
      if (!document.hidden) {
        reconnectTimer = setTimeout(connectSse, 2000);
      }
    };
  }

  function handleVisibilityChange() {
    pageHidden = document.hidden;
    if (pageHidden) {
      // Stop disconnect retries immediately in background, and sleep SSE after a short grace window.
      if (reconnectTimer) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      if (!bgSleepTimer && eventSource) {
        bgSleepTimer = setTimeout(() => {
          bgSleepTimer = null;
          if (document.hidden) {
            closeSse();
          }
        }, BG_SLEEP_GRACE_MS);
      }
    } else {
      if (bgSleepTimer) {
        clearTimeout(bgSleepTimer);
        bgSleepTimer = null;
      }
      if (!eventSource) {
        connectSse();
        if (!logsPaused) {
          api
            .recentLogs(200)
            .then((res) => (logs = res.entries))
            .catch(() => {});
        }
      }
    }
  }

  function handleOpenInCommander(
    graphName: string,
    nodeId: string,
    upstreamId: string | null,
  ) {
    workspace = "commander";
    queueMicrotask(() => {
      commanderRef?.focusTarget(graphName, nodeId, upstreamId);
    });
  }

  onMount(() => {
    try {
      const saved = localStorage.getItem("anymount-theme");
      if (saved === "light" || saved === "dark" || saved === "system") {
        theme = saved;
      }
    } catch {
      // ignore
    }
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    systemDark = mq.matches;
    const onMq = (e: MediaQueryListEvent) => (systemDark = e.matches);
    mq.addEventListener("change", onMq);
    document.addEventListener("visibilitychange", handleVisibilityChange);

    refreshAll();
    api
      .recentLogs(200)
      .then((res) => (logs = res.entries))
      .catch(() => {});
    connectSse();

    return () => {
      mq.removeEventListener("change", onMq);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
    };
  });

  onDestroy(() => {
    clearTimers();
    closeSse();
  });
  function handleGlobalKeyDown(e: KeyboardEvent) {
    if (settingsOpen) return;
    if ((e.ctrlKey || e.metaKey) && e.key === "`") {
      e.preventDefault();
      logsOpen = !logsOpen;
      if (logsOpen) {
        unreadErrors = 0;
        unreadWarns = 0;
      }
      return;
    }
    if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
      if (e.key === "1") {
        e.preventDefault();
        workspace = "canvas";
      } else if (e.key === "2") {
        e.preventDefault();
        workspace = "commander";
      }
    }
  }
</script>

<svelte:window onkeydown={handleGlobalKeyDown} />

<TooltipPrimitive.Provider>
  <Toaster position="top-center" offset={52} theme={isDark ? "dark" : "light"} richColors />

  <div class="flex h-screen w-screen overflow-hidden bg-background text-foreground">
    <!-- Slim 52px Left Icon Rail: ONLY 2 Workspaces (Canvas | Commander) + 2 Global Utilities (Logs | Settings) -->
    <nav class="flex h-full w-13 shrink-0 flex-col items-center justify-between border-r border-border bg-card py-2.5">
      <div class="flex flex-col items-center gap-1.5">
        <!-- Brand Mark -->
        <div
          class="mb-2 flex h-8 w-8 items-center justify-center select-none"
          title="AnyMount"
        >
          <img src="/favicon.svg" alt="AnyMount" class="h-7 w-7" draggable="false" />
        </div>

        <Tooltip text="Graph Canvas (Alt+1)">
          <button
            type="button"
            onclick={() => (workspace = "canvas")}
            aria-label="Graph Canvas"
            class={cn(
              "flex h-9 w-9 items-center justify-center rounded-lg transition-colors cursor-pointer",
              workspace === "canvas"
                ? "bg-primary text-primary-foreground shadow-xs"
                : "text-muted-foreground hover:bg-accent hover:text-foreground",
            )}
          >
            <Workflow class="h-4.5 w-4.5" />
          </button>
        </Tooltip>

        <Tooltip text="VFS Commander (Alt+2)">
          <button
            type="button"
            onclick={() => (workspace = "commander")}
            aria-label="VFS Commander"
            class={cn(
              "flex h-9 w-9 items-center justify-center rounded-lg transition-colors cursor-pointer",
              workspace === "commander"
                ? "bg-primary text-primary-foreground shadow-xs"
                : "text-muted-foreground hover:bg-accent hover:text-foreground",
            )}
          >
            <FolderOpen class="h-4.5 w-4.5" />
          </button>
        </Tooltip>
      </div>

      <div class="flex flex-col items-center gap-1.5">
        <Tooltip text="Logs (Ctrl+`)">
          <button
            type="button"
            onclick={() => {
              logsOpen = !logsOpen;
              if (logsOpen) {
                unreadErrors = 0;
                unreadWarns = 0;
              }
            }}
            aria-label="Toggle Logs"
            class={cn(
              "relative flex h-9 w-9 items-center justify-center rounded-lg transition-colors cursor-pointer",
              logsOpen
                ? "bg-accent text-foreground"
                : "text-muted-foreground hover:bg-accent hover:text-foreground",
            )}
          >
            <Terminal class="h-4.5 w-4.5" />
            {#if unreadErrors > 0}
              <span class="absolute right-1.5 top-1.5 h-2 w-2 rounded-full bg-destructive"></span>
            {:else if unreadWarns > 0}
              <span class="absolute right-1.5 top-1.5 h-2 w-2 rounded-full bg-amber-500"></span>
            {/if}
          </button>
        </Tooltip>

        <Tooltip text="Settings">
          <button
            type="button"
            onclick={() => (settingsOpen = true)}
            aria-label="Settings"
            class="flex h-9 w-9 items-center justify-center rounded-lg text-muted-foreground transition-colors hover:bg-accent hover:text-foreground cursor-pointer"
          >
            <Settings class="h-4.5 w-4.5" />
          </button>
        </Tooltip>
      </div>
    </nav>

    <!-- Main Right Column: Optional Disconnect Banner + Active Workspace + Resizable Logs Drawer -->
    <div class="flex min-w-0 flex-1 flex-col overflow-hidden">
      <!-- Silent when healthy! Only appears when connection actually drops -->
      {#if disconnected}
        <div class="flex h-9 shrink-0 items-center justify-between gap-3 border-b border-destructive/30 bg-destructive/12 px-4 text-xs text-destructive">
          <div class="flex items-center gap-2">
            <WifiOff class="h-3.5 w-3.5" />
            <span>Disconnected from AnyMount background service. Reconnecting...</span>
          </div>
          <Button variant="outline" size="xs" onclick={refreshAll}>
            <RefreshCw class="h-3 w-3" />
            Retry
          </Button>
        </div>
      {/if}

      <div class="relative min-h-0 flex-1 overflow-hidden">
        <!-- Keep both workspaces mounted so open Canvas drafts & Commander pane paths persist across switches -->
        <div class={cn("h-full w-full", workspace !== "canvas" && "hidden")}>
          <CanvasWorkspace
            bind:this={canvasRef}
            bind:activeGraphName
            active={workspace === "canvas" && !pageHidden}
            {graphs}
            {health}
            dark={isDark}
            onRefreshGraphs={refreshGraphsOnly}
            onOpenInCommander={handleOpenInCommander}
          />
        </div>
        <div class={cn("h-full w-full", workspace !== "commander" && "hidden")}>
          <CommanderWorkspace
            bind:this={commanderRef}
            active={workspace === "commander"}
            {graphs}
          />
        </div>
      </div>

      <LogsDrawer
        open={logsOpen}
        {logs}
        paused={logsPaused}
        onClose={() => (logsOpen = false)}
        onTogglePause={() => (logsPaused = !logsPaused)}
        onClear={() => (logs = [])}
      />
    </div>
  </div>

  <SettingsDialog
    bind:open={settingsOpen}
    {theme}
    {health}
    onThemeChange={applyTheme}
    onDaemonStopped={() => (disconnected = true)}
  />
</TooltipPrimitive.Provider>
