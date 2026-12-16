<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { Compartment, EditorState } from "@codemirror/state";
  import { EditorView } from "@codemirror/view";
  import { StreamLanguage } from "@codemirror/language";
  import { toml as tomlMode } from "@codemirror/legacy-modes/mode/toml";
  import {
    createBaseCodeMirrorExtensions,
    makeCodeMirrorTheme,
  } from "$lib/codemirror";

  interface Props {
    value: string;
    dark?: boolean;
    readonly?: boolean;
    onchange?: (next: string) => void;
    onsave?: () => void;
  }

  let {
    value,
    dark = false,
    readonly = false,
    onchange,
    onsave,
  }: Props = $props();

  let hostEl: HTMLDivElement | null = $state(null);
  let view: EditorView | null = null;
  let internalUpdate = false;
  const themeCompartment = new Compartment();

  onMount(() => {
    if (!hostEl) return;
    const state = EditorState.create({
      doc: value,
      extensions: createBaseCodeMirrorExtensions({
        language: StreamLanguage.define(tomlMode),
        readonly,
        dark,
        themeCompartment,
        onSave: () => onsave?.(),
        onDocChange: (next) => {
          if (!internalUpdate) onchange?.(next);
        },
      }),
    });
    view = new EditorView({ state, parent: hostEl });
  });

  $effect(() => {
    const isDark = dark;
    if (view) {
      view.dispatch({
        effects: themeCompartment.reconfigure(makeCodeMirrorTheme(isDark)),
      });
    }
  });

  $effect(() => {
    const incoming = value;
    if (!view) return;
    const current = view.state.doc.toString();
    if (incoming !== current) {
      internalUpdate = true;
      view.dispatch({
        changes: { from: 0, to: current.length, insert: incoming },
      });
      internalUpdate = false;
    }
  });

  onDestroy(() => {
    view?.destroy();
    view = null;
  });
</script>

<div bind:this={hostEl} class="h-full w-full overflow-hidden"></div>
