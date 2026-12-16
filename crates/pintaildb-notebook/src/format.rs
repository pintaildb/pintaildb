//! Format SQL: keywords in capitals, each clause on a line of its own, a long select list one item a line, long
//! conditions one `AND` a line, subqueries indented. Only the space between tokens changes (and the case of keywords):
//! the tokens, strings, quoted names and comments are as written, which [`format`] checks before it answers.

use pintaildb_parser::tokenizer::{Token, TokenType, tokenize_for_highlight};

/// Keywords written in capitals; others (`name`, `year`, which are often columns) are left as typed.
const UPPER: &[&str] = &[
    "ALL",
    "ALTER",
    "AND",
    "ANTI",
    "ANY",
    "AS",
    "ASC",
    "ASOF",
    "ATTACH",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COPY",
    "CREATE",
    "CROSS",
    "CURRENT",
    "DELETE",
    "DESC",
    "DESCRIBE",
    "DETACH",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXCLUDE",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FROM",
    "FULL",
    "GROUP",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "LAST",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATERIALIZED",
    "NATURAL",
    "NOT",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PIVOT",
    "POSITIONAL",
    "PRECEDING",
    "QUALIFY",
    "RECURSIVE",
    "REPLACE",
    "RETURNING",
    "RIGHT",
    "ROW",
    "ROWS",
    "SELECT",
    "SEMI",
    "SET",
    "SHOW",
    "SUMMARIZE",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TO",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNPIVOT",
    "UPDATE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// Keywords written right before a `(` that aren't calls: `IN(1, 2)`, `EXISTS(SELECT …)`, `OVER(…)`.
const TAKES_PARENTHESES: &[&str] = &[
    "ALL", "AND", "ANY", "AS", "CAST", "EXISTS", "FILTER", "FROM", "IN", "JOIN", "NOT", "ON", "OR", "OVER", "SELECT",
    "THEN", "USING", "VALUES", "WHEN", "ELSE", "WHERE", "INTO", "TABLE", "PIVOT", "UNPIVOT", "LATERAL", "BY",
];

/// Keywords a clause starts with, on a line of its own.
const CLAUSES: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "QUALIFY",
    "WINDOW",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "VALUES",
    "SET",
    "RETURNING",
    "WITH",
];

/// Words a join may start with, before its JOIN.
const JOINS: &[&str] = &[
    "JOIN",
    "LEFT",
    "RIGHT",
    "FULL",
    "INNER",
    "CROSS",
    "NATURAL",
    "POSITIONAL",
    "ASOF",
    "SEMI",
    "ANTI",
];

/// A clause longer than this, flat, is broken: its list one item a line, its condition one AND a line.
const LONG: usize = 60;

/// `sql` formatted; `None` when it can't be (it doesn't tokenize, or formatting would change its tokens).
pub fn format(sql: &str) -> Option<String> {
    let tokens: Vec<Token> = tokenize_for_highlight(sql)
        .into_iter()
        .filter(|t| t.token_type != TokenType::EndOfInput && !t.text.is_empty())
        .collect();
    if tokens.is_empty() {
        return Some(sql.trim().to_string());
    }
    let out = Formatter::new(sql, &tokens).run();
    same_tokens(&tokens, &out).then_some(out)
}

/// Whether `formatted` has the tokens of `original`, keywords in any case.
fn same_tokens(original: &[Token], formatted: &str) -> bool {
    let again: Vec<Token> = tokenize_for_highlight(formatted)
        .into_iter()
        .filter(|t| t.token_type != TokenType::EndOfInput && !t.text.is_empty())
        .collect();
    original.len() == again.len()
        && original.iter().zip(&again).all(|(a, b)| {
            a.token_type == b.token_type
                && if a.token_type == TokenType::Keyword {
                    a.text.eq_ignore_ascii_case(&b.text)
                } else {
                    a.text.trim_end() == b.text.trim_end()
                }
        })
}

/// A level of parentheses: a subquery (its clauses on lines of their own) or anything else (a call, a list).
struct Frame {
    subquery: bool,
    /// subqueries open, this one included: the indent of its clauses
    level: usize,
    /// something was written in it yet: its first clause stays on the line of its `(`
    started: bool,
    clause: Option<&'static str>,
    /// the clause's list goes one item a line; its condition one AND a line
    list: bool,
    conditions: bool,
    /// a BETWEEN is waiting for its AND, which isn't broken
    between: bool,
}

impl Frame {
    fn new(subquery: bool, level: usize) -> Frame {
        Frame {
            subquery,
            level,
            started: false,
            clause: None,
            list: false,
            conditions: false,
            between: false,
        }
    }
}

struct Formatter<'a> {
    sql: &'a str,
    tokens: &'a [Token],
    out: String,
    frames: Vec<Frame>,
    /// what goes before the next token, set by the one before it (a line break after a comma)
    next: Option<String>,
    /// a line break before the first item of a select list, past DISTINCT
    first_item: bool,
}

fn indent(level: usize) -> String {
    format!("\n{}", "  ".repeat(level))
}

fn upper(token: &Token) -> Option<&'static str> {
    if token.token_type != TokenType::Keyword {
        return None;
    }
    UPPER.iter().copied().find(|k| k.eq_ignore_ascii_case(&token.text))
}

impl<'a> Formatter<'a> {
    fn new(sql: &'a str, tokens: &'a [Token]) -> Self {
        Formatter {
            sql,
            tokens,
            out: String::new(),
            frames: vec![Frame::new(true, 0)],
            next: None,
            first_item: false,
        }
    }

    fn run(mut self) -> String {
        for i in 0..self.tokens.len() {
            self.token(i);
        }
        // no space at the end of a line
        let lines: Vec<&str> = self.out.lines().map(str::trim_end).collect();
        lines.join("\n").trim().to_string()
    }

    /// The space the SQL had between token `i` and the one before: a line break, a space, or nothing.
    fn gap(&self, i: usize) -> &'a str {
        let previous = &self.tokens[i - 1];
        &self.sql[(previous.offset + previous.text.len()).min(self.tokens[i].offset)..self.tokens[i].offset]
    }

    /// Token `i` itself, a keyword in capitals; but a function named as a keyword (`left(s, 2)`, `first(x)`), a word
    /// right before its `(`, is as typed.
    fn text(&self, i: usize) -> String {
        let token = &self.tokens[i];
        let call = upper(token).is_some_and(|w| !TAKES_PARENTHESES.contains(&w))
            && self
                .tokens
                .get(i + 1)
                .is_some_and(|t| t.text == "(" && t.offset == token.offset + token.text.len());
        match upper(token) {
            Some(word) if !call => word.to_string(),
            _ => token.text.clone(),
        }
    }

    fn word(&self, i: usize) -> Option<&'static str> {
        self.tokens.get(i).and_then(upper)
    }

    /// The tokens after `i` that aren't comments.
    fn ahead(&self, i: usize) -> impl Iterator<Item = (usize, &'a Token)> + 'a {
        let tokens = self.tokens;
        (i + 1..tokens.len())
            .map(move |j| (j, &tokens[j]))
            .filter(|(_, t)| t.token_type != TokenType::Comment)
    }

    /// The flat length of the clause that token `i` starts, and how many items its list has.
    fn clause_size(&self, i: usize) -> (usize, usize) {
        let mut depth = 0usize;
        let mut length = 0;
        let mut items = 1;
        for (j, t) in self.ahead(i) {
            match t.text.as_str() {
                "(" => depth += 1,
                ")" if depth == 0 => break,
                ")" => depth -= 1,
                ";" if depth == 0 => break,
                "," if depth == 0 => items += 1,
                _ => {}
            }
            if depth == 0 && (self.starts_clause(j) || self.starts_join(j)) {
                break;
            }
            length += t.text.len() + 1;
        }
        (length, items)
    }

    fn starts_clause(&self, i: usize) -> bool {
        self.word(i).is_some_and(|w| CLAUSES.contains(&w))
    }

    /// A join starts at `i`: JOIN, or a word joins start with and a JOIN within the next three.
    fn starts_join(&self, i: usize) -> bool {
        match self.word(i) {
            Some("JOIN") => !self
                .word(i.wrapping_sub(1))
                .is_some_and(|w| JOINS.contains(&w) || w == "OUTER"),
            Some(w) if JOINS.contains(&w) => {
                let before = self
                    .word(i.wrapping_sub(1))
                    .is_some_and(|w| JOINS.contains(&w) || w == "OUTER");
                !before && self.ahead(i).take(3).any(|(_, t)| t.text.eq_ignore_ascii_case("JOIN"))
            }
            _ => false,
        }
    }

    fn token(&mut self, i: usize) {
        let token = &self.tokens[i];
        let text = token.text.as_str();
        let word = self.word(i);
        let mut gap = if i == 0 {
            String::new()
        } else {
            let original = self.gap(i);
            let previous = &self.tokens[i - 1];
            let level = self.frames.last().map_or(0, |f| f.level);
            let after_line_comment = previous.token_type == TokenType::Comment && previous.text.starts_with("--");
            if token.token_type == TokenType::Comment {
                // a comment on a line of its own takes the blank line before a statement; one at the end of a line
                // stays there, and what was to go before the next token still does
                if after_line_comment || original.contains(['\n', '\r']) {
                    if self.next.as_deref() == Some("\n\n") {
                        self.next.take().unwrap_or_default()
                    } else {
                        indent(level)
                    }
                } else {
                    " ".to_string()
                }
            } else if after_line_comment {
                // a line comment ends its line: the break due here, else a plain one
                self.next
                    .take()
                    .filter(|n| n.starts_with('\n'))
                    .unwrap_or_else(|| indent(level))
            } else if token.token_type == TokenType::StringLiteral
                && previous.token_type == TokenType::StringLiteral
                && original.contains(['\n', '\r'])
            {
                // 'a'\n'b' is one string: the line break is part of it
                indent(level)
            } else if let Some(next) = self.next.take() {
                next
            } else if previous.text == "," || !original.is_empty() {
                " ".to_string()
            } else {
                String::new()
            }
        };
        if token.token_type == TokenType::Comment {
            self.out.push_str(&gap);
            // a line comment's line break comes from the next token
            self.out.push_str(text.trim_end());
            return;
        }

        let frame = self.frames.last_mut().expect("the statement's frame");
        let level = frame.level;
        if frame.subquery {
            if self.first_item && word != Some("DISTINCT") && word != Some("ALL") {
                self.first_item = false;
                gap = indent(level + 1);
            }
            let clause = word.filter(|w| CLAUSES.contains(w));
            let join = self.starts_join(i);
            let frame = self.frames.last_mut().expect("the statement's frame");
            if let Some(clause) = clause {
                // a set operation's ALL, or WITH's RECURSIVE, follow on their line; ORDER of a window stays
                if frame.started {
                    gap = indent(level);
                }
                frame.clause = Some(clause);
                frame.between = false;
                let (length, items) = self.clause_size(i);
                let frame = self.frames.last_mut().expect("the statement's frame");
                frame.list = clause == "SELECT" && (length > LONG || items > 4);
                frame.conditions = matches!(clause, "WHERE" | "HAVING" | "QUALIFY") && length > LONG;
                if frame.list {
                    self.first_item = true;
                }
            } else if join {
                if frame.started {
                    gap = indent(level);
                }
                frame.clause = Some("JOIN");
                frame.list = false;
                frame.conditions = false;
            } else if word == Some("BETWEEN") {
                frame.between = true;
            } else if matches!(word, Some("AND" | "OR")) && frame.conditions {
                if word == Some("AND") && frame.between {
                    frame.between = false;
                } else {
                    gap = indent(level + 1);
                }
            }
        }

        match text {
            "(" => {
                let subquery = self
                    .ahead(i)
                    .next()
                    .and_then(|(j, _)| self.word(j))
                    .is_some_and(|w| matches!(w, "SELECT" | "WITH" | "FROM" | "VALUES"));
                let level = if subquery { level + 1 } else { level };
                self.write(&gap, "(");
                self.frames.push(Frame::new(subquery, level));
                if subquery {
                    self.next = Some(indent(level));
                }
                return;
            }
            ")" if self.frames.len() > 1 => {
                let frame = self.frames.pop().expect("more than one frame");
                if frame.subquery {
                    gap = indent(frame.level - 1);
                }
                self.write(&gap, ")");
                self.mark_started();
                return;
            }
            ";" => {
                self.write("", ";");
                self.frames.truncate(1);
                self.frames[0] = Frame::new(true, 0);
                self.first_item = false;
                // a blank line between statements
                self.next = Some("\n\n".to_string());
                return;
            }
            "," => {
                self.write("", ",");
                let frame = self.frames.last().expect("the statement's frame");
                if frame.subquery {
                    if frame.list && frame.clause == Some("SELECT") {
                        self.next = Some(indent(frame.level + 1));
                    } else if frame.clause == Some("WITH") {
                        self.next = Some(indent(frame.level));
                    }
                }
                return;
            }
            _ => {}
        }
        let text = self.text(i);
        self.write(&gap, &text);
        self.mark_started();
    }

    fn write(&mut self, gap: &str, text: &str) {
        self.out.push_str(gap);
        self.out.push_str(text);
    }

    fn mark_started(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.started = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::format;

    fn f(sql: &str) -> String {
        format(sql).unwrap_or_else(|| panic!("not formatted: {sql}"))
    }

    #[test]
    fn clauses_go_on_lines_of_their_own() {
        assert_eq!(
            f("select a, b from t where x = 1 order by a"),
            "SELECT a, b\nFROM t\nWHERE x = 1\nORDER BY a"
        );
    }

    #[test]
    fn a_long_select_list_is_one_item_a_line() {
        assert_eq!(
            f("select distinct order_id, customer_name, sum(amount) as total, count(*) n from orders group by all"),
            "SELECT DISTINCT\n  order_id,\n  customer_name,\n  sum(amount) AS total,\n  count(*) n\nFROM orders\nGROUP BY ALL"
        );
    }

    #[test]
    fn long_conditions_break_at_and_but_not_inside_between() {
        assert_eq!(
            f("select * from t where created_at between '2026-01-01' and '2026-02-01' and region = 'north' or flag"),
            "SELECT *\nFROM t\nWHERE created_at BETWEEN '2026-01-01' AND '2026-02-01'\n  AND region = 'north'\n  OR flag"
        );
    }

    #[test]
    fn subqueries_and_ctes_are_indented() {
        assert_eq!(
            f("with a as (select 1 x), b as (select x from a) select * from b join (select 2 y) s on true"),
            "WITH a AS (\n  SELECT 1 x\n),\nb AS (\n  SELECT x\n  FROM a\n)\nSELECT *\nFROM b\nJOIN (\n  SELECT 2 y\n) s ON TRUE"
        );
    }

    #[test]
    fn joins_break_before_their_first_word_and_calls_stay_whole() {
        assert_eq!(
            f("select left(name, 2), first(x), range from a left outer join b using (id) cross join range(3)"),
            "SELECT left(name, 2), first(x), range\nFROM a\nLEFT OUTER JOIN b USING (id)\nCROSS JOIN range(3)"
        );
    }

    #[test]
    fn strings_names_and_comments_stay_as_written() {
        assert_eq!(
            f("select 'from x', \"Select\" -- note\nfrom t /* keep */ where a::int=1"),
            "SELECT 'from x', \"Select\" -- note\nFROM t /* keep */\nWHERE a::int=1"
        );
    }

    #[test]
    fn statements_are_apart() {
        assert_eq!(
            f("create table t as select 1 a; select a from t;"),
            "CREATE TABLE t AS\nSELECT 1 a;\n\nSELECT a\nFROM t;"
        );
    }

    #[test]
    fn a_window_keeps_its_order_by_inline() {
        assert_eq!(
            f("select row_number() over (partition by g order by x) from t"),
            "SELECT row_number() OVER (PARTITION BY g ORDER BY x)\nFROM t"
        );
    }

    #[test]
    fn what_doesnt_tokenize_the_same_is_left_alone() {
        assert_eq!(format("").as_deref(), Some(""));
        // an unterminated string still has its tokens
        assert!(format("select 'abc").is_some());
    }

    #[test]
    fn formatting_twice_changes_nothing() {
        for sql in [
            "select l_returnflag, l_linestatus, sum(l_quantity) as sum_qty, sum(l_extendedprice * (1 - l_discount)) as sum_disc_price, avg(l_discount) as avg_disc, count(*) as count_order from lineitem where l_shipdate <= date '1998-12-01' - interval 90 day group by l_returnflag, l_linestatus order by l_returnflag, l_linestatus",
            "select s_name, count(*) as numwait from supplier, lineitem l1, orders, nation where s_suppkey = l1.l_suppkey and o_orderkey = l1.l_orderkey and o_orderstatus = 'F' and exists (select * from lineitem l2 where l2.l_orderkey = l1.l_orderkey and l2.l_suppkey <> l1.l_suppkey) and not exists (select * from lineitem l3 where l3.l_orderkey = l1.l_orderkey and l3.l_receiptdate > l3.l_commitdate) group by s_name order by numwait desc, s_name limit 100",
            "-- first\nselect 1; -- after\n/* block */ select case when x > 1 then 'a' else 'b' end from (values (1), (2)) t(x) union all select 3",
            "insert into t values (1, 'a'), (2, 'b'); update t set a = 1 where b = 2 returning *",
            "from t select a where a in (select a from u)",
            "select order_id, -- the key\n customer_name, region_name, amount, sum(amount) over () from orders",
        ] {
            let once = f(sql);
            assert_eq!(f(&once), once, "{sql}");
        }
    }
}
