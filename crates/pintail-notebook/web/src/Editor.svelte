<script lang="ts" module>
  export type RunMode = 'next' | 'stay' | 'insert';
</script>

<script lang="ts">
  // A CodeMirror 6 editor for a SQL or Markdown cell. Shift+Enter runs and moves on, Ctrl/Cmd+Enter runs and stays,
  // Alt+Enter runs and adds a cell below, Escape leaves; `mark` underlines an error's place.
  import { onMount } from 'svelte';
  import { basicSetup } from 'codemirror';
  import { EditorView, keymap, Decoration, type DecorationSet } from '@codemirror/view';
  import { Compartment, EditorState, Prec, StateEffect, StateField } from '@codemirror/state';
  import { sql, PostgreSQL } from '@codemirror/lang-sql';
  import { markdown } from '@codemirror/lang-markdown';
  import { closeCompletion, completeFromList, ifNotIn, type CompletionContext } from '@codemirror/autocomplete';
  import { catalog } from './catalog.svelte';
  import { completionNamespace, looseCompletions } from './completion';
  import { HighlightStyle, syntaxHighlighting } from '@codemirror/language';
  import { tags } from '@lezer/highlight';

  interface Props {
    value: string;
    language?: 'sql' | 'markdown';
    onchange: (value: string) => void;
    onrun: (mode: RunMode) => void;
    onescape?: () => void;
    onfocus?: () => void;
    mark?: { from: number; to: number } | null;
    autofocus?: boolean;
  }
  let { value, language = 'sql', onchange, onrun, onescape, onfocus, mark = null, autofocus = false }: Props = $props();

  export function focus(at: 'start' | 'end' = 'end') {
    if (!view) return;
    view.focus();
    view.dispatch({ selection: { anchor: at === 'start' ? 0 : view.state.doc.length } });
  }

  /** Puts `text` in place of the selection, and the cursor after it. */
  export function insert(text: string) {
    if (!view) return;
    const { from, to } = view.state.selection.main;
    view.dispatch({ changes: { from, to, insert: text }, selection: { anchor: from + text.length }, scrollIntoView: true });
    view.focus();
  }

  let host: HTMLDivElement;
  let view: EditorView | undefined;

  // the SQL language with the catalog's tables, columns and functions to complete; set again when the catalog changes
  const sqlSupport = new Compartment();
  function sqlExtension() {
    const { namespace, defaultSchema } = completionNamespace(catalog.schema.tables);
    const loose = completeFromList(looseCompletions(catalog.schema.tables, catalog.schema.functions));
    return [
      sql({ dialect: PostgreSQL, upperCaseKeywords: true, schema: namespace, defaultSchema }),
      PostgreSQL.language.data.of({
        // not after a `.`: there lang-sql completes the columns of that table only
        autocomplete: ifNotIn(['QuotedIdentifier', 'String', 'LineComment', 'BlockComment'], (context: CompletionContext) =>
          context.matchBefore(/\.[\w$]*$/) ? null : loose(context),
        ),
      }),
    ];
  }

  const setMark = StateEffect.define<{ from: number; to: number } | null>();
  const markField = StateField.define<DecorationSet>({
    create: () => Decoration.none,
    update(marks, tr) {
      marks = marks.map(tr.changes);
      for (const effect of tr.effects) {
        if (effect.is(setMark)) {
          const m = effect.value;
          marks = m && m.to > m.from ? Decoration.set([Decoration.mark({ class: 'cm-sql-error' }).range(m.from, m.to)]) : Decoration.none;
        }
      }
      // an edit clears the mark: the error was about the text as it was
      return tr.docChanged ? Decoration.none : marks;
    },
    provide: (f) => EditorView.decorations.from(f),
  });

  const colours = HighlightStyle.define([
    { tag: tags.keyword, color: 'var(--kw)', fontWeight: '500' },
    { tag: [tags.string, tags.special(tags.string)], color: 'var(--str)' },
    { tag: [tags.number, tags.bool, tags.null], color: 'var(--num)' },
    { tag: [tags.lineComment, tags.blockComment], color: 'var(--mute)', fontStyle: 'italic' },
    { tag: [tags.typeName, tags.standard(tags.name)], color: 'var(--type)' },
    { tag: tags.operator, color: 'var(--ink)' },
  ]);

  const theme = EditorView.theme({
    '&': { fontSize: '13.5px', backgroundColor: 'transparent', color: 'var(--ink)' },
    '.cm-content': { fontFamily: 'var(--mono)', padding: '10px 0', caretColor: 'var(--ink)' },
    '.cm-gutters': { backgroundColor: 'transparent', border: 'none', color: 'var(--mute)' },
    '.cm-activeLine, .cm-activeLineGutter': { backgroundColor: 'var(--active)' },
    '&.cm-focused': { outline: 'none' },
    '.cm-sql-error': { textDecoration: 'underline wavy var(--err)', textUnderlineOffset: '3px', backgroundColor: 'var(--errbg)' },
    '.cm-selectionBackground, &.cm-focused .cm-selectionBackground': { backgroundColor: 'var(--sel) !important' },
    '.cm-tooltip': { backgroundColor: 'var(--bg)', border: '1px solid var(--line)' },
  });

  onMount(() => {
    view = new EditorView({
      parent: host,
      state: EditorState.create({
        doc: value,
        extensions: [
          Prec.highest(
            keymap.of([
              { key: 'Shift-Enter', run: (v) => (closeCompletion(v), onrun('next'), true) },
              { key: 'Mod-Enter', run: (v) => (closeCompletion(v), onrun('stay'), true) },
              { key: 'Alt-Enter', run: (v) => (closeCompletion(v), onrun('insert'), true) },
              { key: 'Escape', run: () => (onescape ? (onescape(), true) : false) },
            ]),
          ),
          basicSetup,
          language === 'sql' ? sqlSupport.of(sqlExtension()) : markdown(),
          syntaxHighlighting(colours),
          theme,
          markField,
          EditorView.lineWrapping,
          EditorView.updateListener.of((u) => {
            if (u.docChanged) onchange(u.state.doc.toString());
          }),
          // a list of completions left open in a cell the cursor has left would cover the next one
          EditorView.domEventHandlers({ blur: (_, v) => void closeCompletion(v) }),
          EditorView.focusChangeEffect.of((_, focusing) => {
            if (focusing) onfocus?.();
            return null;
          }),
          EditorView.contentAttributes.of({ 'aria-label': language === 'sql' ? 'SQL' : 'Markdown' }),
        ],
      }),
    });
    if (autofocus) focus();
    return () => view?.destroy();
  });

  $effect(() => {
    // read here, so the effect runs again when the catalog changes
    void catalog.schema;
    if (view && language === 'sql') view.dispatch({ effects: sqlSupport.reconfigure(sqlExtension()) });
  });

  $effect(() => {
    const m = mark;
    if (!view || (!m && !view.state.field(markField).size)) return;
    const length = view.state.doc.length;
    const clamped = m ? { from: Math.min(m.from, length), to: Math.min(m.to, length) } : null;
    view.dispatch({
      effects: setMark.of(clamped),
      selection: clamped ? { anchor: clamped.from } : undefined,
      scrollIntoView: !!clamped,
    });
  });
</script>

<div class="editor" bind:this={host}></div>

<style>
  .editor { min-height: 72px; }
</style>
