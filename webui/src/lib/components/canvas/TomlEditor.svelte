<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { EditorState, Compartment } from "@codemirror/state";
  import {
    EditorView,
    keymap,
    lineNumbers,
    highlightActiveLine,
    highlightActiveLineGutter,
    drawSelection,
  } from "@codemirror/view";
  import {
    defaultKeymap,
    history,
    historyKeymap,
    indentWithTab,
  } from "@codemirror/commands";
  import {
    StreamLanguage,
    HighlightStyle,
    syntaxHighlighting,
    bracketMatching,
  } from "@codemirror/language";
  import { search, searchKeymap } from "@codemirror/search";
  import { toml as tomlMode } from "@codemirror/legacy-modes/mode/toml";
  import { tags as t } from "@lezer/highlight";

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

  const lightHighlight = HighlightStyle.define([
    { tag: t.comment, color: "#6b7280", fontStyle: "italic" },
    { tag: [t.keyword, t.atom], color: "#7c3aed", fontWeight: "600" },
    { tag: [t.propertyName, t.variableName], color: "#0f766e" },
    { tag: t.string, color: "#b45309" },
    { tag: t.number, color: "#2563eb" },
    { tag: t.bool, color: "#9333ea" },
    { tag: t.bracket, color: "#4f46e5", fontWeight: "600" },
  ]);

  const darkHighlight = HighlightStyle.define([
    { tag: t.comment, color: "#71717a", fontStyle: "italic" },
    { tag: [t.keyword, t.atom], color: "#c084fc", fontWeight: "600" },
    { tag: [t.propertyName, t.variableName], color: "#5eead4" },
    { tag: t.string, color: "#fbbf24" },
    { tag: t.number, color: "#60a5fa" },
    { tag: t.bool, color: "#c084fc" },
    { tag: t.bracket, color: "#818cf8", fontWeight: "600" },
  ]);

  function makeThemeExt(isDark: boolean) {
    return [
      syntaxHighlighting(isDark ? darkHighlight : lightHighlight),
      EditorView.theme(
        {
          "&": { height: "100%" },
          ".cm-scroller": { overflow: "auto", fontFamily: '"JetBrains Mono", ui-monospace, monospace' },
          ".cm-content": { padding: "12px 0" },
          ".cm-line": { padding: "0 14px" },
        },
        { dark: isDark },
      ),
    ];
  }

  onMount(() => {
    if (!hostEl) return;
    const state = EditorState.create({
      doc: value,
      extensions: [
        lineNumbers(),
        highlightActiveLineGutter(),
        highlightActiveLine(),
        drawSelection(),
        history(),
        bracketMatching(),
        search({ top: true }),
        StreamLanguage.define(tomlMode),
        EditorState.readOnly.of(readonly),
        themeCompartment.of(makeThemeExt(dark)),
        keymap.of([
          {
            key: "Mod-s",
            run: () => {
              onsave?.();
              return true;
            },
          },
          indentWithTab,
          ...searchKeymap,
          ...historyKeymap,
          ...defaultKeymap,
        ]),
        EditorView.updateListener.of((update) => {
          if (update.docChanged && !internalUpdate) {
            onchange?.(update.state.doc.toString());
          }
        }),
      ],
    });
    view = new EditorView({ state, parent: hostEl });
  });

  $effect(() => {
    const isDark = dark;
    if (view) {
      view.dispatch({
        effects: themeCompartment.reconfigure(makeThemeExt(isDark)),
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
