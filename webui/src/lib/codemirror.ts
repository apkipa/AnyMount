import { Compartment, EditorState, type Extension } from "@codemirror/state";
import {
  EditorView,
  drawSelection,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
} from "@codemirror/view";
import {
  defaultKeymap,
  history,
  historyKeymap,
  indentWithTab,
} from "@codemirror/commands";
import {
  HighlightStyle,
  bracketMatching,
  syntaxHighlighting,
} from "@codemirror/language";
import { search, searchKeymap } from "@codemirror/search";
import { tags as t } from "@lezer/highlight";

export const lightHighlight = HighlightStyle.define([
  { tag: t.comment, color: "#6b7280", fontStyle: "italic" },
  { tag: [t.keyword, t.atom], color: "#7c3aed", fontWeight: "600" },
  { tag: [t.propertyName, t.variableName], color: "#0f766e" },
  { tag: t.string, color: "#b45309" },
  { tag: t.number, color: "#2563eb" },
  { tag: t.bool, color: "#9333ea" },
  { tag: t.bracket, color: "#4f46e5", fontWeight: "600" },
]);

export const darkHighlight = HighlightStyle.define([
  { tag: t.comment, color: "#71717a", fontStyle: "italic" },
  { tag: [t.keyword, t.atom], color: "#c084fc", fontWeight: "600" },
  { tag: [t.propertyName, t.variableName], color: "#5eead4" },
  { tag: t.string, color: "#fbbf24" },
  { tag: t.number, color: "#60a5fa" },
  { tag: t.bool, color: "#c084fc" },
  { tag: t.bracket, color: "#818cf8", fontWeight: "600" },
]);

export interface CodeMirrorThemeOptions {
  fontSize?: string;
  fontFamily?: string;
}

export function makeCodeMirrorTheme(
  isDark: boolean,
  opts?: CodeMirrorThemeOptions,
): Extension {
  const rootStyle: Record<string, string> = { height: "100%" };
  if (opts?.fontSize) rootStyle.fontSize = opts.fontSize;
  return [
    syntaxHighlighting(isDark ? darkHighlight : lightHighlight),
    EditorView.theme(
      {
        "&": rootStyle,
        ".cm-scroller": {
          overflow: "auto",
          fontFamily:
            opts?.fontFamily ??
            '"JetBrains Mono", "Cascadia Code", ui-monospace, monospace',
        },
        ".cm-content": { padding: "12px 0" },
        ".cm-line": { padding: "0 14px" },
      },
      { dark: isDark },
    ),
  ];
}

export function createBaseCodeMirrorExtensions(opts: {
  language: Extension;
  readonly: boolean;
  dark: boolean;
  themeCompartment: Compartment;
  themeOpts?: CodeMirrorThemeOptions;
  onSave?: () => void;
  onDocChange?: (next: string) => void;
}): Extension[] {
  return [
    lineNumbers(),
    highlightActiveLineGutter(),
    highlightActiveLine(),
    drawSelection(),
    history(),
    bracketMatching(),
    search({ top: true }),
    opts.language,
    EditorState.readOnly.of(opts.readonly),
    opts.themeCompartment.of(makeCodeMirrorTheme(opts.dark, opts.themeOpts)),
    keymap.of([
      {
        key: "Mod-s",
        run: () => {
          opts.onSave?.();
          return true;
        },
      },
      indentWithTab,
      ...searchKeymap,
      ...historyKeymap,
      ...defaultKeymap,
    ]),
    EditorView.updateListener.of((update) => {
      if (update.docChanged) {
        opts.onDocChange?.(update.state.doc.toString());
      }
    }),
  ];
}
