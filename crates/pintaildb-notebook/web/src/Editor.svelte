<script lang="ts" module>
  export type RunMode = 'next' | 'stay' | 'insert';
</script>

<script lang="ts">
  // A CodeMirror 6 editor for a SQL or Markdown cell. Shift+Enter runs and moves on, Ctrl/Cmd+Enter runs and stays,
  // Alt+Enter runs and adds a cell below, Escape leaves; `mark` underlines an error's place.
  import { onMount } from 'svelte';
  import { isolateHistory } from '@codemirror/commands';
  import { basicSetup } from 'codemirror';
  import { EditorView, keymap, Decoration, hoverTooltip, type DecorationSet } from '@codemirror/view';
  import { Compartment, EditorState, Prec, StateEffect, StateField } from '@codemirror/state';
  import { sql, schemaCompletionSource, PostgreSQL, SQLDialect } from '@codemirror/lang-sql';
  import { closeCompletion, completionStatus, ifNotIn, startCompletion, type CompletionContext, type CompletionSource } from '@codemirror/autocomplete';
  import { catalog } from './catalog.svelte';
  import { currentInputs, type Param } from './api.svelte';
  import { completionNamespace, looseCompletions, quoter, ranked, type Loose } from './completion';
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
    /** the cursor went up from the first line, or down from the last: to the cell before or after */
    onleave?: (direction: 'up' | 'down') => void;
  }
  let { value, language = 'sql', onchange, onrun, onescape, onfocus, mark = null, autofocus = false, onleave }: Props = $props();

  export function focus(at: 'start' | 'end' = 'end') {
    if (!view) return;
    view.focus();
    view.dispatch({ selection: { anchor: at === 'start' ? 0 : view.state.doc.length } });
    // CodeMirror's focus doesn't scroll: a cell made below a tall result would take the typing out of sight
    view.dom.scrollIntoView({ block: 'nearest' });
  }

  /** Puts `text` in place of `from`..`to`, the cursor after it, and the focus in the editor (unless `focus` is false:
   * Find's Replace keeps it in its box). */
  export function replace(from: number, to: number, text: string, focus = true) {
    if (!view) return;
    const end = view.state.doc.length;
    from = Math.min(from, end);
    to = Math.min(Math.max(from, to), end);
    view.dispatch({ changes: { from, to, insert: text }, selection: { anchor: from + text.length }, scrollIntoView: true });
    if (focus) view.focus();
  }

  /** Selects `from`..`to` and scrolls it into view, leaving the focus where it is. */
  export function select(from: number, to: number) {
    if (!view) return;
    const end = view.state.doc.length;
    view.dispatch({ selection: { anchor: Math.min(from, end), head: Math.min(to, end) }, scrollIntoView: true });
    view.dom.scrollIntoView({ block: 'nearest' });
  }

  /** The whole text, put in place by one change (which Ctrl/⌘+Z undoes); the cursor stays near where it was. */
  export function setText(text: string) {
    if (!view || text === view.state.doc.toString()) return;
    const at = Math.min(view.state.selection.main.head, text.length);
    // a step of its own in the undo history, not joined to the typing just before it
    view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text }, selection: { anchor: at }, annotations: isolateHistory.of('full') });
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

  // the SQL language, completing the catalog's tables, columns and functions. The sources read the catalog when they
  // run, so a catalog read again after a run needs no new configuration (which would close an open completion list).
  let built: { schema: typeof catalog.schema; dialect: SQLDialect; schemaSource: CompletionSource; loose: Loose[] } | null = null;
  function catalogSources(dialect: SQLDialect) {
    const schema = catalog.schema;
    if (built?.schema !== schema || built.dialect !== dialect) {
      const quote = quoter(schema.keywords.reserved);
      const { namespace, defaultSchema } = completionNamespace(schema.tables, quote);
      built = {
        schema,
        dialect,
        schemaSource: schemaCompletionSource({ dialect, schema: namespace, defaultSchema }),
        loose: looseCompletions(schema.tables, schema.functions, quote),
      };
    }
    return built;
  }

  // PintailDB's own keywords, once the catalog has them (PostgreSQL's until then): no PostgreSQL-only words offered or
  // coloured, and no upper-case copies of the functions the catalog lists
  const TYPES =
    'bigint binary bit bitstring blob bool boolean bpchar bytea char date datetime decimal double enum float float4 float8 ' +
    'hugeint int int1 int128 int16 int2 int32 int4 int64 int8 integer interval json list long map numeric real short ' +
    'signed smallint string struct text time timestamp timestamptz tinyint ubigint uhugeint uinteger union usmallint ' +
    'utinyint uuid varbinary varchar';
  // one dialect for the keywords, shared by every editor: the catalog sends a new list on every read
  const dialects = new Map<string, SQLDialect>();
  function dialectOf(keywords: string[]): SQLDialect {
    if (!keywords.length) return PostgreSQL;
    const key = keywords.join(' ').toLowerCase();
    let dialect = dialects.get(key);
    if (!dialect) {
      dialect = SQLDialect.define({
        keywords: key,
        types: TYPES,
        builtin: '',
        doubleDollarQuotedStrings: true,
        operatorChars: '+-*/<>!=~&|^%#@?:',
        specialVar: '$?',
        identifierQuotes: '"',
        caseInsensitiveIdentifiers: true,
      });
      dialects.set(key, dialect);
    }
    return dialect;
  }
  /** Names at a word: the loose names, columns of the tables the cell names first. */
  function looseSource(dialect: SQLDialect) {
    return (context: CompletionContext) => {
      const word = context.matchBefore(/[\w$]+/);
      if (!word && !context.explicit) return null;
      // `$name` is an input's: the input source has those
      if (word?.text.startsWith('$')) return null;
      const words = new Set(context.state.doc.toString().toLowerCase().match(/[\w$]+/g) ?? []);
      return { from: word ? word.from : context.pos, options: ranked(catalogSources(dialect).loose, words), validFor: /^[\w$]*$/ };
    };
  }
  const shownValue = (p: Param) => (p.value === null ? 'NULL' : p.type === 'text' ? `'${p.value}'` : p.value);
  /** The notebook's inputs after a `$`: `$region`, with its kind and value. */
  function inputSource(context: CompletionContext) {
    const word = context.matchBefore(/\$[A-Za-z_0-9]*$/);
    if (!word) return null;
    const inputs = currentInputs();
    if (!inputs.length) return null;
    return {
      from: word.from,
      options: inputs.map((p) => ({ label: `$${p.name}`, type: 'variable', detail: `${p.type} = ${shownValue(p)}`, boost: 10 })),
      validFor: /^\$[\w]*$/,
    };
  }
  /** Over `$name`: the input's value, or that no input has that name. */
  const inputHover = hoverTooltip((view, pos) => {
    const line = view.state.doc.lineAt(pos);
    const at = pos - line.from;
    for (const m of line.text.matchAll(/(?<![\w$])\$([A-Za-z_][A-Za-z0-9_]*)/g)) {
      const start = m.index;
      const end = start + m[0].length;
      if (at < start || at > end) continue;
      const input = currentInputs().find((p) => p.name === m[1]);
      return {
        pos: line.from + start,
        end: line.from + end,
        above: true,
        create: () => {
          const dom = document.createElement('div');
          dom.className = 'cm-input-hover';
          dom.textContent = input ? `$${input.name} · ${input.type} = ${shownValue(input)}` : `No input is named $${m[1]}`;
          return { dom };
        },
      };
    }
    return null;
  });
  function sqlExtension(dialect: SQLDialect) {
    return [
      inputHover,
      dialect.language.data.of({ autocomplete: ifNotIn(['QuotedIdentifier', 'String', 'LineComment', 'BlockComment'], inputSource) }),
      sql({ dialect, upperCaseKeywords: true }),
      dialect.language.data.of({ autocomplete: (context: CompletionContext) => catalogSources(dialect).schemaSource(context) }),
      dialect.language.data.of({
        // not after a `.`: there the schema source completes the columns of that table only
        autocomplete: ifNotIn(['QuotedIdentifier', 'String', 'LineComment', 'BlockComment'], (context: CompletionContext) =>
          context.matchBefore(/\.[\w$]*$/) ? null : looseSource(dialect)(context),
        ),
      }),
    ];
  }
  const sqlCompartment = new Compartment();
  let dialectInUse: SQLDialect = dialectOf(catalog.schema.keywords.all);
  // Markdown highlighting (with the HTML, CSS and JavaScript it embeds) is loaded when a Markdown cell is first
  // edited, not with the page
  const markdownSupport = new Compartment();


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
    // scrolled to with room for the cell's header above and a line below
    '&': { fontSize: '13.5px', backgroundColor: 'transparent', color: 'var(--ink)', scrollMarginTop: '64px', scrollMarginBottom: '24px' },
    '.cm-content': { fontFamily: 'var(--mono)', padding: '10px 0', caretColor: 'var(--ink)' },
    '.cm-gutters': { backgroundColor: 'transparent', border: 'none', color: 'var(--mute)' },
    // no band on the cursor's line: it hid the selection, which is drawn behind the text
    '.cm-activeLine, .cm-activeLineGutter': { backgroundColor: 'transparent' },
    // basicSetup draws its own cursor, black unless the theme is marked dark: give it the text colour
    '.cm-cursor, .cm-dropCursor': { borderLeftColor: 'var(--ink)', borderLeftWidth: '2px' },
    '&.cm-focused': { outline: 'none' },
    '.cm-tooltip-autocomplete ul li[aria-selected]': { backgroundColor: 'var(--sel)', color: 'var(--ink)' },
    '.cm-sql-error': { textDecoration: 'underline wavy var(--err)', textUnderlineOffset: '3px', backgroundColor: 'var(--errbg)' },
    '.cm-selectionBackground, &.cm-focused .cm-selectionBackground': { backgroundColor: 'var(--sel) !important' },
    '.cm-tooltip': { backgroundColor: 'var(--bg)', border: '1px solid var(--line)' },
    '.cm-input-hover': { font: '12.5px var(--mono)', padding: '3px 8px', color: 'var(--ink)' },
  });

  onMount(() => {
    view = new EditorView({
      parent: host,
      state: EditorState.create({
        doc: value,
        extensions: [
          Prec.highest(
            keymap.of([
              { key: 'Shift-Enter', run: (v) => (ran(v), onrun('next'), true) },
              { key: 'Mod-Enter', run: (v) => (ran(v), onrun('stay'), true) },
              { key: 'Alt-Enter', run: (v) => (ran(v), onrun('insert'), true) },
              { key: 'Escape', run: () => (onescape ? (onescape(), true) : false) },
            ]),
          ),
          // up from the first line or down from the last goes to the cell before or after, as in Jupyter; below the
          // completion list's own keys, above plain cursor motion
          Prec.high(
            keymap.of([
              {
                key: 'ArrowUp',
                run: (v) => {
                  const { main } = v.state.selection;
                  if (!onleave || !main.empty || v.state.doc.lineAt(main.head).number !== 1) return false;
                  onleave('up');
                  return true;
                },
              },
              {
                key: 'ArrowDown',
                run: (v) => {
                  const { main } = v.state.selection;
                  if (!onleave || !main.empty || v.state.doc.lineAt(main.head).number !== v.state.doc.lines) return false;
                  onleave('down');
                  return true;
                },
              },
            ]),
          ),
          basicSetup,
          language === 'sql' ? sqlCompartment.of(sqlExtension(dialectInUse)) : markdownSupport.of([]),
          syntaxHighlighting(colours),
          theme,
          markField,
          EditorView.lineWrapping,
          EditorView.updateListener.of((u) => {
            if (u.docChanged) onchange(u.state.doc.toString());
            if (u.transactions.some((tr) => tr.isUserEvent('input.type'))) lastTyped = Date.now();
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
    if (language === 'markdown')
      import('@codemirror/lang-markdown').then(({ markdown }) => view?.dispatch({ effects: markdownSupport.reconfigure(markdown()) }));
    return () => view?.destroy();
  });

  // when you typed last, to ask again for completions that were made from the catalog before it changed
  let lastTyped = 0;

  /** The cell runs: its list closes, and the catalog read after the run doesn't open it again. */
  function ran(v: EditorView) {
    closeCompletion(v);
    lastTyped = 0;
  }

  // completions shown while a word is typed are kept for the rest of the word: when the catalog changes while a
  // list is open, or while you are typing a word (a run made a table), ask again, so the new names show without
  // starting the word over. Otherwise nothing opens: a run's catalog read doesn't pop a list up by itself.
  $effect(() => {
    void catalog.schema;
    if (!view || language !== 'sql' || !view.hasFocus) return;
    const head = view.state.selection.main.head;
    const typing = Date.now() - lastTyped < 3000 && /[\w$]/.test(view.state.sliceDoc(head - 1, head));
    if (completionStatus(view.state) !== null || typing) startCompletion(view);
  });

  // the dialect follows the keywords once the catalog brings them
  $effect(() => {
    const dialect = dialectOf(catalog.schema.keywords.all);
    if (!view || language !== 'sql' || dialect === dialectInUse) return;
    dialectInUse = dialect;
    view.dispatch({ effects: sqlCompartment.reconfigure(sqlExtension(dialect)) });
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
  .editor { min-height: 44px; }
</style>
