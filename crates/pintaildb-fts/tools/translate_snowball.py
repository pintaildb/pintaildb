#!/usr/bin/env python3
"""Translates the C that Snowball generated for the extension's libstemmer into the Rust of src/snowball/.

    python3 -I tools/translate_snowball.py <snowball dir of the extension> src/snowball

<snowball dir> is `third_party/snowball` of the extension's source: it reads `libstemmer/modules.h` for the
names of the UTF-8 stemmers and `src_c/stem_UTF_8_<language>.c` for each, and writes `<language>.rs` for each
and `mod.rs`. The generated C is regular: its routines are statements over the runtime's functions, and its
gotos jump forward to a label in the same or an enclosing block. A goto becomes a `break` out of a labeled
block that ends at its label; loops, `do { } while (0)` and switches get labels so `break` and `continue` say
where they go. Every local is an `i32` declared at the top of its routine.
"""

import os
import re
import sys

# --------------------------------------------------------------------------- tokens

TOKEN = re.compile(
    r"""\s*(?:
        (?P<num>0[xX][0-9a-fA-F]+|\d+)
      | (?P<chr>'(?:\\.|[^'\\])')
      | (?P<id>[A-Za-z_]\w*)
      | (?P<op>->|\+\+|--|<<|>>|<=|>=|==|!=|&&|\|\||\+=|-=|[-+*/%<>=!&|^~?:;,.(){}\[\]])
    )""",
    re.VERBOSE,
)


def tokenize(text):
    tokens = []
    pos = 0
    text = text.rstrip()
    while pos < len(text):
        m = TOKEN.match(text, pos)
        if not m:
            raise SyntaxError("cannot tokenize at: " + text[pos : pos + 40])
        pos = m.end()
        for kind in ("num", "chr", "id", "op"):
            if m.group(kind) is not None:
                tokens.append((kind, m.group(kind)))
                break
    return tokens


def char_value(lit):
    body = lit[1:-1]
    if body.startswith("\\"):
        return {"\\'": 39, '\\"': 34, "\\\\": 92, "\\n": 10, "\\t": 9, "\\0": 0}[body]
    return ord(body)


# --------------------------------------------------------------------------- parser


class Parser:
    def __init__(self, tokens):
        self.t = tokens
        self.i = 0

    def peek(self, k=0):
        return self.t[self.i + k] if self.i + k < len(self.t) else (None, None)

    def next(self):
        tok = self.t[self.i]
        self.i += 1
        return tok

    def expect(self, value):
        tok = self.next()
        if tok[1] != value:
            raise SyntaxError("expected %r, got %r at token %d" % (value, tok, self.i))
        return tok

    def accept(self, value):
        if self.peek()[1] == value:
            self.i += 1
            return True
        return False

    # statements

    def block(self):
        self.expect("{")
        items = []
        while not self.accept("}"):
            items.append(self.statement())
        return ("block", items)

    def statement(self):
        kind, value = self.peek()
        if value == "{":
            return self.block()
        if value == ";":
            self.next()
            return ("empty",)
        if kind == "id" and value in ("int", "unsigned", "symbol"):
            return self.declaration()
        if value == "if":
            self.next()
            self.expect("(")
            cond = self.expr()
            self.expect(")")
            then = self.statement()
            other = None
            if self.accept("else"):
                other = self.statement()
            return ("if", cond, then, other)
        if value == "while":
            self.next()
            self.expect("(")
            cond = self.expr()
            self.expect(")")
            return ("while", cond, self.statement())
        if value == "do":
            self.next()
            body = self.statement()
            self.expect("while")
            self.expect("(")
            cond = self.expr()
            self.expect(")")
            self.expect(";")
            return ("dowhile", body, cond)
        if value == "for":
            self.next()
            self.expect("(")
            init = self.expr()
            self.expect(";")
            cond = self.expr()
            self.expect(";")
            step = self.expr()
            self.expect(")")
            return ("for", init, cond, step, self.statement())
        if value == "switch":
            self.next()
            self.expect("(")
            subject = self.expr()
            self.expect(")")
            self.expect("{")
            cases = []
            while not self.accept("}"):
                labels = []
                while True:
                    if self.accept("case"):
                        labels.append(self.expr())
                        self.expect(":")
                    elif self.accept("default"):
                        self.expect(":")
                        labels.append(None)
                    else:
                        break
                if not labels:
                    raise SyntaxError("statement outside a case")
                body = []
                while self.peek()[1] not in ("case", "default", "}"):
                    body.append(self.statement())
                cases.append((labels, body))
            return ("switch", subject, cases)
        if value == "break":
            self.next()
            self.expect(";")
            return ("break",)
        if value == "continue":
            self.next()
            self.expect(";")
            return ("continue",)
        if value == "goto":
            self.next()
            label = self.next()[1]
            self.expect(";")
            return ("goto", label)
        if value == "return":
            self.next()
            if self.accept(";"):
                return ("return", None)
            e = self.expr()
            self.expect(";")
            return ("return", e)
        if kind == "id" and self.peek(1)[1] == ":":
            self.next()
            self.next()
            return ("label", value)
        e = self.expr()
        self.expect(";")
        return ("expr", e)

    def declaration(self):
        if self.accept("unsigned"):
            self.expect("char")
        elif self.accept("symbol"):
            self.expect("*")
        else:
            self.expect("int")
        decls = []
        while True:
            name = self.next()[1]
            init = None
            if self.accept("="):
                init = self.assign()
            decls.append(("decl", name, init))
            if not self.accept(","):
                break
        self.expect(";")
        return ("block_inline", decls)

    # expressions (C precedence)

    def expr(self):
        return self.assign()

    def assign(self):
        left = self.ternary()
        op = self.peek()[1]
        if op in ("=", "+=", "-="):
            self.next()
            right = self.assign()
            return ("assign", op, left, right)
        return left

    def ternary(self):
        cond = self.binary(0)
        if self.accept("?"):
            a = self.assign()
            self.expect(":")
            b = self.ternary()
            return ("ternary", cond, a, b)
        return cond

    LEVELS = [
        ["||"],
        ["&&"],
        ["|"],
        ["^"],
        ["&"],
        ["==", "!="],
        ["<", ">", "<=", ">="],
        ["<<", ">>"],
        ["+", "-"],
        ["*", "/", "%"],
    ]

    def binary(self, level):
        if level == len(self.LEVELS):
            return self.unary()
        left = self.binary(level + 1)
        while self.peek()[0] == "op" and self.peek()[1] in self.LEVELS[level]:
            op = self.next()[1]
            right = self.binary(level + 1)
            left = ("bin", op, left, right)
        return left

    def unary(self):
        kind, value = self.peek()
        if value in ("!", "-", "~"):
            self.next()
            return ("unary", value, self.unary())
        if value == "&":
            self.next()
            return ("addr", self.unary())
        if value == "(" and self.peek(1)[1] in ("SN_local", "symbol", "const", "struct"):
            raise SyntaxError("cast in an expression")
        return self.postfix()

    def postfix(self):
        e = self.primary()
        while True:
            value = self.peek()[1]
            if value == "(":
                self.next()
                args = []
                if not self.accept(")"):
                    while True:
                        args.append(self.assign())
                        if self.accept(")"):
                            break
                        self.expect(",")
                e = ("call", e, args)
            elif value == "[":
                self.next()
                index = self.expr()
                self.expect("]")
                e = ("index", e, index)
            elif value == "->":
                self.next()
                e = ("arrow", e, self.next()[1])
            elif value in ("++", "--"):
                self.next()
                e = ("postinc", value, e)
            else:
                return e

    def primary(self):
        kind, value = self.next()
        if kind == "num":
            return ("num", int(value, 0))
        if kind == "chr":
            return ("num", char_value(value))
        if kind == "id":
            return ("id", value)
        if value == "(":
            e = self.expr()
            self.expect(")")
            return e
        raise SyntaxError("unexpected token %r" % (value,))


# --------------------------------------------------------------------------- expressions to Rust

BASE_FIELDS = {"p", "c", "l", "lb", "bra", "ket", "af"}

# runtime functions whose first argument is the environment
ENV_FUNCS = {
    "in_grouping_U": "in_grouping_u",
    "in_grouping_b_U": "in_grouping_b_u",
    "out_grouping_U": "out_grouping_u",
    "out_grouping_b_U": "out_grouping_b_u",
    "eq_s": "eq_s",
    "eq_s_b": "eq_s_b",
    "slice_from_s": "slice_from_s",
    "slice_del": "slice_del",
    "insert_s": "insert_s",
    "replace_s": "replace_s",
}
# runtime functions whose first argument is the buffer
BUFFER_FUNCS = {"skip_utf8", "skip_b_utf8", "len_utf8"}


def bind_then_call(name, env, args):
    """`name(env, args)`, the arguments that read the environment evaluated first (as C does) so that the
    mutable borrow of the environment comes after them."""
    reads = [k for k, a in enumerate(args) if "z." in a]
    if not reads:
        return "%s(%s)" % (name, ", ".join([env] + args))
    lets = "; ".join("let a%d = %s" % (k, args[k]) for k in reads)
    names = ["a%d" % k if k in reads else a for k, a in enumerate(args)]
    return "{ %s; %s(%s) }" % (lets, name, ", ".join([env] + names))


class Function:
    """The translation state of one routine."""

    def __init__(self, translator):
        self.tr = translator
        self.locals = []
        self.label_count = 0

    def new_label(self):
        self.label_count += 1
        return "'l%d" % self.label_count

    # expressions: (code, kind) with kind "int" or "bool"

    def int_(self, e):
        code, kind = self.ex(e)
        return code if kind == "int" else "(%s as i32)" % code

    def bool_(self, e):
        code, kind = self.ex(e)
        return code if kind == "bool" else "(%s != 0)" % code

    def lvalue(self, e):
        if e[0] == "arrow" and e[1] == ("id", "z"):
            field = e[2]
            if field in BASE_FIELDS:
                if field == "p":
                    raise SyntaxError("assignment to z->p")
                return "z.e.%s" % field
            raise SyntaxError("unknown base field " + field)
        if e[0] == "arrow" and e[1] == ("id", "zl"):
            return "z.%s" % e[2]
        if e[0] == "id":
            if e[1] not in self.locals:
                raise SyntaxError("unknown local " + e[1])
            return e[1]
        raise SyntaxError("not an lvalue: %r" % (e,))

    def ex(self, e):
        tag = e[0]
        if tag == "num":
            return str(e[1]), "int"
        if tag == "id":
            name = e[1]
            if name in self.locals:
                return name, "int"
            if name == "NULL":
                raise SyntaxError("NULL in an expression")
            # a table
            return name, "int"
        if tag == "arrow":
            if e[1] == ("id", "z") and e[2] == "p":
                return "&z.e.p", "buf"
            return self.lvalue(e), "int"
        if tag == "index":
            target = e[1]
            if target == ("arrow", ("id", "z"), "p"):
                return "i32::from(z.e.p[(%s) as usize])" % self.int_(e[2]), "int"
            raise SyntaxError("index of %r" % (target,))
        if tag == "unary":
            op = e[1]
            if op == "!":
                return "!%s" % self.bool_(e[2]), "bool"
            return "(%s%s)" % ("-" if op == "-" else "!", self.int_(e[2])), "int"
        if tag == "bin":
            op, a, b = e[1], e[2], e[3]
            if op in ("&&", "||"):
                return "(%s %s %s)" % (self.bool_(a), op, self.bool_(b)), "bool"
            if op in ("==", "!=", "<", ">", "<=", ">="):
                return "(%s %s %s)" % (self.int_(a), op, self.int_(b)), "bool"
            return "(%s %s %s)" % (self.int_(a), op, self.int_(b)), "int"
        if tag == "ternary":
            return "(if %s { %s } else { %s })" % (self.bool_(e[1]), self.int_(e[2]), self.int_(e[3])), "int"
        if tag == "call":
            return self.call(e), "int"
        if tag == "assign":
            raise SyntaxError("assignment inside an expression")
        if tag == "postinc":
            raise SyntaxError("++/-- inside an expression")
        raise SyntaxError("expression %r" % (e,))

    def call(self, e):
        func = e[1]
        if func[0] != "id":
            raise SyntaxError("call of %r" % (func,))
        name = func[1]
        args = e[2]
        if name in ("find_among", "find_among_b"):
            z, table, size, callback = args
            if z != ("id", "z"):
                raise SyntaxError("find_among on another environment")
            cb = "None" if callback == ("num", 0) else "Some(%s as fn(&mut Z) -> i32)" % callback[1]
            return "%s(z, %s, %s, %s)" % (name, table[1], self.int_(size), cb)
        if name in ENV_FUNCS:
            if args[0] != ("id", "z"):
                raise SyntaxError(name + " on another environment")
            rest = [self.arg(a) for a in args[1:]]
            return bind_then_call(ENV_FUNCS[name], "&mut z.e", rest)
        if name in BUFFER_FUNCS:
            if args[0] != ("arrow", ("id", "z"), "p"):
                raise SyntaxError(name + " of another buffer")
            rest = [self.arg(a) for a in args[1:]]
            return "%s(&z.e.p%s)" % (name, "".join(", " + r for r in rest))
        if name == "slice_to":
            z, target = args
            field = target[1][2] if target[0] == "addr" and target[1][0] == "arrow" else None
            if z != ("id", "z") or field is None:
                raise SyntaxError("slice_to of %r" % (target,))
            return (
                "{ let mut t = std::mem::take(&mut z.%s); let r = slice_to(&mut z.e, &mut t); z.%s = t; r }"
                % (field, field)
            )
        if name in ("insert_v", "eq_v_b", "eq_v", "slice_from_v"):
            var = args[-1]
            if var[0] != "arrow" or var[1] != ("id", "zl"):
                raise SyntaxError(name + " of %r" % (var,))
            field = var[2]
            plain = {"insert_v": "insert_s", "eq_v_b": "eq_s_b", "eq_v": "eq_s", "slice_from_v": "slice_from_s"}[name]
            rest = [self.int_(a) for a in args[1:-1]] + ["t.len() as i32", "&t"]
            return "{ let t = z.%s.clone(); %s }" % (field, bind_then_call(plain, "&mut z.e", rest))
        if name.startswith("r_") or name.startswith("af_"):
            if args != [("id", "z")]:
                raise SyntaxError("routine called on another environment")
            return "%s(z)" % name
        raise SyntaxError("unknown function " + name)

    def arg(self, a):
        if a[0] == "id" and a[1] not in self.locals:
            return a[1]
        return self.int_(a)

    # statements

    def collect_locals(self, s):
        tag = s[0]
        if tag == "decl":
            if s[1] not in self.locals:
                self.locals.append(s[1])
        for child in s[1:]:
            if isinstance(child, tuple) and child and isinstance(child[0], str):
                self.collect_locals(child)
            elif isinstance(child, list):
                for c in child:
                    if isinstance(c, tuple) and c and isinstance(c[0], str):
                        self.collect_locals(c)
                    elif isinstance(c, tuple):  # a switch case (labels, body)
                        for b in c[1]:
                            self.collect_locals(b)

    def flatten(self, items):
        out = []
        for s in items:
            if s[0] == "block_inline":
                out.extend(s[1])
            else:
                out.append(s)
        return out

    def gotos(self, s, acc):
        tag = s[0]
        if tag == "goto":
            acc.add(s[1])
            return acc
        for child in s[1:]:
            if isinstance(child, tuple) and child and isinstance(child[0], str):
                self.gotos(child, acc)
            elif isinstance(child, list):
                for c in child:
                    if isinstance(c, tuple) and c and isinstance(c[0], str):
                        self.gotos(c, acc)
                    elif isinstance(c, tuple):
                        for b in c[1]:
                            self.gotos(b, acc)
        return acc

    def stmts(self, items, ctx, indent):
        """The statements of a list, its labels turned into labeled blocks."""
        items = self.flatten(items)
        markers = {s[1]: k for k, s in enumerate(items) if s[0] == "label"}
        ranges = []
        for label, end in markers.items():
            uses = [k for k, s in enumerate(items) if label in self.gotos(s, set())]
            if not uses:
                continue
            if max(uses) > end:
                raise SyntaxError("backward goto to " + label)
            ranges.append([min(uses), end, label])
        changed = True
        while changed:
            changed = False
            for a in ranges:
                for b in ranges:
                    if a is not b and a[0] < b[0] < a[1] < b[1]:
                        b[0] = a[0]
                        changed = True
        return self.emit_range(items, 0, len(items), ranges, ctx, indent)

    def emit_range(self, items, start, end, ranges, ctx, indent):
        out = []
        k = start
        while k < end:
            outer = [r for r in ranges if r[0] == k and r[1] <= end and not (r[0] == start and r[1] == end)]
            if outer:
                r = max(outer, key=lambda r: r[1])
                inner = [x for x in ranges if x is not r and r[0] <= x[0] and x[1] <= r[1]]
                pad = "    " * indent
                out.append("%s'%s: {" % (pad, r[2]))
                out.extend(self.emit_range(items, r[0], r[1], inner, ctx, indent + 1))
                out.append(pad + "}")
                k = r[1]
                continue
            out.extend(self.stmt(items[k], ctx, indent))
            k += 1
        return out

    def stmt(self, s, ctx, indent):
        pad = "    " * indent
        tag = s[0]
        if tag == "block":
            return [pad + "{"] + self.stmts(s[1], ctx, indent + 1) + [pad + "}"]
        if tag in ("empty", "label"):
            return []
        if tag == "decl":
            if s[2] is None:
                return []
            return ["%s%s = %s;" % (pad, s[1], self.int_(s[2]))]
        if tag == "expr":
            return [pad + self.expr_stmt(s[1]) + ";"]
        if tag == "return":
            if s[1] is None:
                raise SyntaxError("return without a value")
            return ["%sreturn %s;" % (pad, self.int_(s[1]))]
        if tag == "goto":
            return ["%sbreak '%s;" % (pad, s[1])]
        if tag == "break":
            return ["%sbreak %s;" % (pad, ctx["break"])]
        if tag == "continue":
            kind, label = ctx["continue"]
            return ["%s%s %s;" % (pad, "break" if kind == "do" else "continue", label)]
        if tag == "if":
            out = ["%sif %s {" % (pad, self.bool_(s[1]))]
            out += self.stmts([s[2]], ctx, indent + 1)
            if s[3] is not None:
                out.append(pad + "} else {")
                out += self.stmts([s[3]], ctx, indent + 1)
            out.append(pad + "}")
            return out
        if tag == "while":
            label = self.new_label()
            inner = dict(ctx, **{"break": label, "continue": ("loop", label)})
            cond = s[1]
            if cond == ("num", 1):
                head = "%s%s: loop {" % (pad, label)
            else:
                head = "%s%s: while %s {" % (pad, label, self.bool_(cond))
            return [head] + self.stmts([s[2]], inner, indent + 1) + [pad + "}"]
        if tag == "dowhile":
            if s[2] != ("num", 0):
                raise SyntaxError("do-while with a condition")
            label = self.new_label()
            inner = dict(ctx, **{"break": label, "continue": ("do", label)})
            return ["%s%s: {" % (pad, label)] + self.stmts([s[1]], inner, indent + 1) + [pad + "}"]
        if tag == "for":
            label = self.new_label()
            inner = dict(ctx, **{"break": label, "continue": ("for", None)})
            out = ["%s%s;" % (pad, self.expr_stmt(s[1]))]
            out.append("%s%s: while %s {" % (pad, label, self.bool_(s[2])))
            out += self.stmts([s[4]], inner, indent + 1)
            out.append("%s    %s;" % (pad, self.expr_stmt(s[3])))
            out.append(pad + "}")
            return out
        if tag == "switch":
            label = self.new_label()
            inner = dict(ctx, **{"break": label})
            out = ["%s%s: {" % (pad, label), "%s    match %s {" % (pad, self.int_(s[1]))]
            has_default = False
            for n, (labels, body) in enumerate(s[2]):
                flat = self.flatten(body)
                last = flat[-1][0] if flat else None
                if n + 1 < len(s[2]) and last not in ("break", "return", "goto", "continue"):
                    raise SyntaxError("switch case falls through")
                pats = []
                for lab in labels:
                    if lab is None:
                        has_default = True
                        pats.append("_")
                    else:
                        pats.append(self.int_(lab))
                out.append("%s        %s => {" % (pad, " | ".join(pats)))
                out += self.stmts(body, inner, indent + 3)
                out.append(pad + "        }")
            if not has_default:
                out.append(pad + "        _ => {}")
            out.append(pad + "    }")
            out.append(pad + "}")
            return out
        raise SyntaxError("statement %r" % (s,))

    def expr_stmt(self, e):
        if e[0] == "assign":
            op, left, right = e[1], e[2], e[3]
            return "%s %s %s" % (self.lvalue(left), op, self.int_(right))
        if e[0] == "postinc":
            return "%s %s 1" % (self.lvalue(e[2]), "+=" if e[1] == "++" else "-=")
        code, kind = self.ex(e)
        return code if e[0] != "call" else "%s" % code


# --------------------------------------------------------------------------- files


def strip_comments(text):
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    text = re.sub(r"^#.*$", "", text, flags=re.M)
    return text


def bytes_of(body):
    values = []
    for kind, value in tokenize(body):
        if kind == "num":
            values.append(int(value, 0))
        elif kind == "chr":
            values.append(char_value(value))
        elif value != ",":
            raise SyntaxError("byte list: " + value)
    return values


def find_matching(text, open_at):
    depth = 0
    for i in range(open_at, len(text)):
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return i
    raise SyntaxError("unbalanced braces")


def translate(language, source):
    text = strip_comments(source)
    text = text.replace("((SN_local *)z)->", "zl->")
    out = []
    # the stemmer's variables
    fields = []
    m = re.search(r"struct SN_local \{(.*?)\};", text, re.S)
    if m:
        for line in m.group(1).split(";"):
            line = line.strip()
            if not line or line.startswith("struct SN_env"):
                continue
            name = line.split()[-1].lstrip("*")
            fields.append(name)
    # byte strings and groupings
    consts = []
    for m in re.finditer(r"static const (?:symbol|unsigned char) (\w+)\[\d*\] = \{([^}]*)\};", text):
        consts.append("const %s: &[u8] = &%s;" % (m.group(1), "[" + ", ".join(str(b) for b in bytes_of(m.group(2))) + "]"))
    # among tables
    for m in re.finditer(r"static const struct among (\w+)\[(\d+)\] =\s*\{", text):
        end = find_matching(text, m.end() - 1)
        entries = re.findall(r"\{([^{}]*)\}", text[m.end() : end])
        rows = []
        for entry in entries:
            parts = [p.strip() for p in entry.split(",")]
            size, s, substring_i, result, function = parts
            s_code = "&[]" if s == "0" else s
            if s != "0" and int(size) != -1:
                pass
            rows.append(
                "    Among { s: %s, substring_i: %s, result: %s, function: %s },"
                % (s_code, substring_i, result, function)
            )
        if len(rows) != int(m.group(2)):
            raise SyntaxError("among size of " + m.group(1))
        consts.append("const %s: &[Among] = &[\n%s\n];" % (m.group(1), "\n".join(rows)))
    # routines
    functions = []
    for m in re.finditer(r"(?:static|extern) int (\w+)\(struct SN_env \* z\) \{", text):
        name = m.group(1)
        end = find_matching(text, m.end() - 1)
        body = text[m.end() - 1 : end + 1]
        parser = Parser(tokenize(body))
        block = parser.block()
        if parser.i != len(parser.t):
            raise SyntaxError("trailing tokens in " + name)
        fn = Function(None)
        fn.collect_locals(block)
        try:
            lines = fn.stmts(block[1], {"break": None, "continue": None}, 1)
        except SyntaxError as err:
            raise SyntaxError("%s %s: %s" % (language, name, err))
        rust_name = "stem" if name.endswith("_UTF_8_stem") else name
        head = "%sfn %s(z: &mut Z) -> i32 {" % ("pub(super) " if rust_name == "stem" else "", rust_name)
        decl = ["    let mut %s: i32 = 0;" % v for v in fn.locals]
        # what a routine whose body can fall off its end gives (C has none: each ends in a return)
        tail = ["    0"] if not lines or not lines[-1].strip().startswith("return ") else []
        functions.append("\n".join([head] + decl + lines + tail + ["}"]))
    # the field initial values of create_env are all 0 or an empty string
    header = [
        "//! Generated by tools/translate_snowball.py from the extension's `src_c/stem_UTF_8_%s.c`; do not edit." % language,
        "",
        "use super::runtime::*;",
        "",
        "#[derive(Default)]",
        "pub(super) struct Z {",
        "    pub(super) e: SnEnv,",
    ]
    for f in fields:
        header.append("    %s: %s," % (f, "Vec<u8>" if f.startswith("s_") else "i32"))
    header += ["}", "", "impl HasEnv for Z {", "    fn env(&mut self) -> &mut SnEnv {", "        &mut self.e", "    }", "}", ""]
    return "\n".join(header + consts + [""] + ["\n\n".join(functions)]) + "\n"


def module_names(modules_h):
    """(alias, language) of every UTF-8 stemmer of libstemmer, in its order."""
    names = []
    for m in re.finditer(r'\{"(\w+)", ENC_UTF_8, (\w+)_UTF_8_create_env', modules_h):
        names.append((m.group(1), m.group(2)))
    algorithms = re.search(r"algorithm_names\[\] = \{(.*?)\};", modules_h, re.S).group(1)
    listed = re.findall(r'"(\w+)"', algorithms)
    return names, listed


def main():
    source_dir, out_dir = sys.argv[1], sys.argv[2]
    with open(os.path.join(source_dir, "libstemmer", "modules.h")) as f:
        names, listed = module_names(f.read())
    languages = sorted({lang for _, lang in names})
    for lang in languages:
        with open(os.path.join(source_dir, "src_c", "stem_UTF_8_%s.c" % lang)) as f:
            code = translate(lang, f.read())
        with open(os.path.join(out_dir, "%s.rs" % lang), "w") as f:
            f.write(code)
    mod = [
        "//! The Snowball stemmers of the extension's libstemmer, translated to Rust by tools/translate_snowball.py.",
        "//! Generated; do not edit.",
        "",
        "#![allow(",
        "    non_upper_case_globals,",
        "    non_snake_case,",
        "    unused_labels,",
        "    unused_assignments,",
        "    unused_mut,",
        "    unused_variables,",
        "    unused_parens,",
        "    unreachable_code,",
        "    unused_braces,",
        "    dead_code,",
        "    clippy::all",
        ")]",
        "",
        "pub mod runtime;",
    ]
    mod += ["mod %s;" % lang for lang in languages]
    mod += [
        "",
        "/// `algorithm_names`: what `sb_stemmer_list` gives, the names the error of an unknown stemmer lists.",
        "pub const ALGORITHM_NAMES: &[&str] = &[%s];" % ", ".join('"%s"' % n for n in listed),
        "",
        "/// `sb_stemmer_new(name, \"UTF_8\")` and `sb_stemmer_stem`: `word` stemmed by the stemmer `name` (one of",
        "/// libstemmer's names or aliases), or `None` if there is no such stemmer.",
        "pub fn stem(name: &str, word: &[u8]) -> Option<Vec<u8>> {",
        "    macro_rules! run {",
        "        ($lang:ident) => {{",
        "            let mut z = $lang::Z::default();",
        "            z.e.set_current(word);",
        "            $lang::stem(&mut z);",
        "            z.e.p.truncate(z.e.l as usize);",
        "            Some(z.e.p)",
        "        }};",
        "    }",
        "    match name {",
    ]
    by_lang = {}
    for alias, lang in names:
        by_lang.setdefault(lang, []).append(alias)
    for lang in languages:
        mod.append("        %s => run!(%s)," % (" | ".join('"%s"' % a for a in by_lang[lang]), lang))
    mod += ["        _ => None,", "    }", "}", ""]
    with open(os.path.join(out_dir, "mod.rs"), "w") as f:
        f.write("\n".join(mod))


if __name__ == "__main__":
    main()
