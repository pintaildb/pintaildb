# pintaildb-parser: design

For people working on the crate. To use it, see [`README.md`](README.md).

The SQL parser of PintailDB. It turns SQL text into the unbound AST (`ast::Statement`) that the binder in
`pintaildb-core` resolves, and it also provides what tools need from the grammar without running a query: SQL
autocompletion, syntax highlighting tokens, the SQL formatter and the keyword lists. It uses only
`pintaildb-common` (for `Error`, `LogicalType` and string helpers); `pintaildb-core`, `pintaildb-database`, the shell
(`pintaildb-cli`), `pintaildb-notebook` and `pintaildb-excel` use it.

## How SQL is parsed

```
SQL text
  │  unicode::strip_unicode_spaces    Unicode spaces become ASCII spaces, byte offsets kept
  │  tokenizer::tokenize              keywords, identifiers, literals, operators, ';'
  ▼
Vec<Token>
  │  matcher::Matcher                 match the PEG rule `Statement`, once per statement
  ▼
ParseNode tree (one per statement)
  │  transformer::Transformer         build AST nodes rule by rule
  ▼
Vec<ast::Statement>
```

All of this runs on a parser thread from `pool` (see below); `parse_ast` and its variants hand the work over and
wait for the result. `parse` stops after the matcher and returns the parse trees.

## Design

**The grammar is data, read at run time.** The PEG grammar is a text file, `grammar/inlined_grammar.gram`,
compiled into the crate with `include_str!`. `Grammar::pintaildb` compiles it once per process into a `Rule` per
name, each a tree of `Node`s (sequence, ordered choice, optional, `*`, `+`, literal, rule reference). Compiling
expands the grammar's macros (`List(D)`, `Parens(D)`) inline, turns a choice made only of literals (such as a
keyword list) into a `LiteralSet` matched with one hash lookup, and replaces the rules for identifiers, numbers,
strings and operators with `Terminal` matchers written in Rust. It then checks that every rule reachable from
`Program`, `Statement` or `Start` compiled. Changing the syntax is usually a grammar edit plus a transformer
case; no parser code is generated.

**Matching works on tokens, not characters.** The hand-written tokenizer produces `Token`s with their byte
offsets, and the matcher compares literals with token text case-insensitively. The same tokenizer has a
highlight mode that keeps comments and a completion mode that finds the word being typed.

**The matcher is a recursive PEG interpreter.** `Matcher::match_rule` walks a rule's nodes with ordered choice
and greedy repetition and builds a `ParseNode` tree in which every named rule that matched is a `Rule` node.
Packrat memoization is limited to the rules in `MEMOIZED_RULES` (`Expression`, `TableRef`, `Identifier`,
`ColId` and the catalog and schema qualifications): memoizing every rule costs more than the backtracking it
saves. A memoized result is an `Arc<ParseNode>`, shared by every tree that uses it rather than copied. The
matcher records the furthest token it reached (`max_position`), which is where a syntax error points.

**Deep nesting is bounded by stack use, not by counting.** Parsing recurses once per nesting level, so it runs on
threads with a 512 MiB stack (`pool::PARSER_STACK_SIZE`); starting a thread costs about as much as parsing a
statement, so up to 8 idle threads are kept for reuse. The matcher notes the stack address when it starts and
fails cleanly once matching has used more than `DEFAULT_STACK_BUDGET` (448 MiB), which `parse` reports as the
`max_expression_depth` error rather than a crash. The transformer counts expression depth against
`max_expression_depth` (default 1000, from `ParserOptions`) and applies the same stack check. Dropping a parse
tree recurses only to 256 levels and continues with an explicit stack, so a deep tree can be dropped on a thread
with a normal stack.

**The transformer finds a rule's parts by name.** `Transformer` dispatches with a `match` on the rule name
(`statement_kind` for statements, `expr_inner` for expressions). Inside a rule it looks parts up with `sub`,
`subs` and `req`, which search the rule's sequences, choices, optionals and repetitions for a sub-rule of a given
name but do not descend into other rules. A grammar change that adds or reorders parts of a rule therefore does
not shift what the transformer reads. Statements other than SELECT are in `transformer/statements.rs` and the
files under it; options the engine does not support (such as `VACUUM FULL`) return a `NotImplemented` error.

**The AST is plain data that prints as SQL.** `Statement` is an enum; `QueryNode`, `TableRef` and `Expr` are
structs with public fields around a `QueryNodeKind`, `TableRefKind` or `ExprKind` enum. The transformer builds
them and the binder matches on them. Each implements
`Display`, which renders SQL that parses again; `tests/transform.rs` checks the parser by comparing these
renderings. An `Expr` keeps its `QueryLocation` in the text, so errors in later stages can point at it.

**One grammar serves parsing, completion and highlighting.** Given a cursor, the matcher collects what may come
next (`MatcherSuggestion`: a keyword, or a kind of name such as a table or column) as it matches.
`autocomplete::auto_complete` turns those into candidates through a `CatalogProvider` that the caller supplies
and ranks them against the unfinished last word. The keyword categories in `keywords` come from the
`grammar/keywords/*.list` files, and `pintaildb-database` hands `keywords::is_keyword` to `pintaildb-common` so that
identifiers are quoted when they are keywords. The formatter (`sql_formatter`) has its own token pass and works on
tokens, not the AST, so it lays out any text it is given.

## Where to add things

| To add | Start in |
|---|---|
| new syntax | the rule in `grammar/inlined_grammar.gram`, then the matching case in `transformer.rs` or `transformer/statements/` |
| a new statement | its rule in the grammar, a `Statement` variant (and `Display`) in `ast.rs`, and a case in `statement_kind` in `transformer/statements.rs` |
| a new expression form | an `ExprKind` variant (and `Display`) in `ast.rs` and a case in `expr_inner` in `transformer.rs` |
| a keyword | the right list under `grammar/keywords/` |
| a kind of autocomplete suggestion | `SuggestionState` in `matcher.rs` and the candidates in `autocomplete.rs` |
| a formatter rule | `sql_formatter.rs` |

## Files

Every source file, by module.

| File | What it does |
|---|---|
| `src/lib.rs` | The entry points: `parse` (one `ParsedStatement` parse tree per statement), `parse_ast` / `parse_ast_with` / `parse_ast_with_text` (AST statements, with `ParserOptions`), `recognize`, `completion_suggestions`, `highlight_tokens` and the syntax error messages. |
| `src/ast.rs` | The unbound AST (`Statement`, `SelectStatement`, `QueryNode`, `Expr`, `Literal`, `QualifiedName`, ...) and its `Display`, which renders SQL that parses again; `sql_identifier` and `sql_string` quoting helpers. |
| `src/autocomplete.rs` | `auto_complete`: suggests what may follow the input, using the grammar and a `CatalogProvider` for names, ranked against the unfinished last word (`Suggestion`, `Candidate`). |
| `src/grammar.rs` | `Grammar`: compiles the PEG grammar text into rules (`Rule`, `Node`, `Terminal`); `Grammar::pintaildb` returns the built-in grammar. |
| `src/keywords.rs` | Keyword categories from the keyword lists: `categories`, `is_keyword`, `is_reserved` and `keyword_list` (what `pintaildb_keywords()` returns). |
| `src/matcher.rs` | `Matcher`: matches tokens against grammar rules and builds the parse tree (`ParseNode`, `TerminalValue`); also gathers autocomplete suggestions (`MatcherSuggestion`, `SuggestionState`). |
| `src/pool.rs` | A pool of parser threads with large stacks, kept for reuse because parsing recurses deeply. |
| `src/sql_formatter.rs` | `format_sql` with `FormatterConfig` and `KeywordCase`: the SQL pretty-printer behind `pintaildb_format_sql` and `EXPLAIN (SQL)`. |
| `src/tokenizer.rs` | `tokenize` into `Token`s, plus `tokenize_for_highlight` (keeps comments) and `tokenize_for_completion` (finds the word being completed). |
| `src/transformer.rs` | `Transformer`: turns parse trees into the AST, handling SELECT and expressions; `visit_expr_mut` and the query-node visitors. |
| `src/transformer/statements.rs` | Transformers for the statements other than SELECT: CREATE, INSERT, UPDATE, DELETE, DROP, SET, PRAGMA, PREPARE/EXECUTE, transactions and more. |
| `src/transformer/statements/alter.rs` | ALTER, COMMENT ON and SHOW / DESCRIBE / SUMMARIZE. |
| `src/transformer/statements/match_recognize.rs` | MATCH_RECOGNIZE: row pattern recognition over a table. |
| `src/transformer/statements/pivot.rs` | `top_level_statement`, PIVOT / UNPIVOT statements and table operators, MERGE INTO and NEAREST joins. |
| `src/transformer/statements/utility.rs` | COPY, EXPORT / IMPORT, ATTACH, VACUUM / ANALYZE and LOAD / INSTALL, with their shared option lists. |
| `src/unicode.rs` | `strip_unicode_spaces`: replaces Unicode spaces outside quotes and comments with ASCII spaces, keeping byte offsets. |
| `grammar/` | The PEG grammar (`inlined_grammar.gram`) and the keyword lists by category (`keywords/*.list`), compiled into the crate with `include_str!`. |
