#!/usr/bin/env python3
"""Count the assertion sites of a black-box shell suite (scripts/ci/check-suite-floors.sh).

A site is a call of an assertion helper in command position: ok and bad, every function whose body calls a helper
(transitively), and any extra roots named on the command line. The file is lexed with a nesting stack (single and
double quotes, command substitutions, backticks, brace expansions, arithmetic, heredocs, comments), so a quote
inside a command substitution inside a double-quoted string cannot flip the state for the rest of the file. Quoted
text is dropped; command substitutions are kept as code. Usage: suite-sites.py FILE [EXTRA_ROOT ...]
"""
import re
import sys

BT = "`"
DB = "${"
SEPS = re.compile(r"&&|\|\||;;|;|\||&|\(|\)|[{}]|\n")
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
ASSIGN = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=\S*\s*")
LEAD = re.compile(r"(?:if|then|do|else|elif|while|until|time|!)(?:\s+|$)")
DEF = re.compile(r"(?m)^[ \t]*(?:function[ \t]+([A-Za-z_][A-Za-z0-9_]*)(?:[ \t]*\(\))?|([A-Za-z_][A-Za-z0-9_]*)[ \t]*\(\))[ \t]*")
ISO = re.compile(r"RESTACT_ISOLATION=process")
HEREDOC = re.compile(r"<<(-?)[ \t]*(?:'([^'\n]*)'|\"([^\"\n]*)\"|\\?([A-Za-z_][A-Za-z0-9_]*))")


class Unbalanced(Exception):
    pass


class Lexer:
    def __init__(self, text):
        self.s = text
        self.n = len(text)
        self.pending = []  # heredoc tags waiting for the next newline
        self.skipped = []  # (start, end) of comments and heredoc bodies

    def heredocs(self, i):
        """i is just past a newline: skip the bodies of the pending heredocs."""
        start = i
        for tag, dash in self.pending:
            while i < self.n:
                j = self.s.find("\n", i)
                j = self.n if j < 0 else j
                line = self.s[i:j]
                i = min(j + 1, self.n)
                if (line.strip() if dash else line) == tag:
                    break
        self.pending = []
        self.skipped.append((start, i))
        return i

    def skip_braces(self, i):
        """i is just past the opening of a brace expansion: skip to its matching close (quotes honoured)."""
        depth = 1
        while i < self.n and depth:
            c = self.s[i]
            if c == "\\":
                i += 2
                continue
            if c == "'":
                j = self.s.find("'", i + 1)
                if j < 0:
                    raise Unbalanced("a single-quoted string never closes")
                i = j + 1
                continue
            if c == '"':
                i = self.dq(i + 1)[1]
                continue
            if c == "$" and self.s.startswith("$(", i) and not self.s.startswith("$((", i):
                i = self.code(i + 2, True)[1]
                continue
            if c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
            i += 1
        return i

    def dq(self, i):
        """i is just past an opening double quote. Returns (code kept from substitutions, index past the close)."""
        out = []
        while i < self.n:
            c = self.s[i]
            if c == "\\":
                i += 2
            elif c == '"':
                return "".join(out), i + 1
            elif self.s.startswith("$((", i):
                i = self.arith(i + 3)
            elif self.s.startswith("$(", i):
                code, i = self.code(i + 2, True)
                out.append(" ( " + code + " ) ")
            elif self.s.startswith(DB, i):
                i = self.skip_braces(i + 2)
            elif c == BT:
                code, i = self.backtick(i + 1)
                out.append(" ( " + code + " ) ")
            else:
                i += 1
        raise Unbalanced("a double-quoted string never closes")

    def arith(self, i):
        depth = 2
        while i < self.n and depth:
            c = self.s[i]
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
            i += 1
        return i

    def backtick(self, i):
        out = []
        while i < self.n and self.s[i] != BT:
            if self.s[i] == "\\":
                i += 2
                continue
            out.append(self.s[i])
            i += 1
        if i >= self.n:
            raise Unbalanced("a backtick substitution never closes")
        return "".join(out), i + 1

    def code(self, i, nested):
        """Lex shell code from i. In a substitution (nested) stop at the unmatched ')'. Returns (code, index)."""
        out = []
        depth = 0
        while i < self.n:
            c = self.s[i]
            if c == "\\":
                out.append(" ")
                i += 2
            elif c == "#" and (i == 0 or self.s[i - 1] in " \t\n;(&|"):
                j = self.s.find("\n", i)
                j = self.n if j < 0 else j
                self.skipped.append((i, j))
                i = j
            elif c == "'":
                j = self.s.find("'", i + 1)
                if j < 0:
                    raise Unbalanced("a single-quoted string never closes")
                i = j + 1
                out.append("''")
            elif c == '"':
                code, i = self.dq(i + 1)
                out.append('""' + code)
            elif self.s.startswith("$'", i):
                i += 2
                while i < self.n and self.s[i] != "'":
                    i += 2 if self.s[i] == "\\" else 1
                if i >= self.n:
                    raise Unbalanced("a $'...' string never closes")
                i += 1
                out.append("''")
            elif self.s.startswith("((", i):
                i = self.arith(i + 2)
                out.append(" 0 ")
            elif self.s.startswith("$((", i):
                i = self.arith(i + 3)
                out.append(" 0 ")
            elif self.s.startswith("$(", i):
                code, i = self.code(i + 2, True)
                out.append(" ( " + code + " ) ")
            elif self.s.startswith(DB, i):
                i = self.skip_braces(i + 2)
                out.append("x")
            elif c == BT:
                code, i = self.backtick(i + 1)
                out.append(" ( " + code + " ) ")
            elif self.s.startswith("<<<", i):
                out.append("<<<")
                i += 3
            elif self.s.startswith("<<", i):
                m = HEREDOC.match(self.s, i)
                if m:
                    self.pending.append((m.group(2) or m.group(3) or m.group(4), m.group(1) == "-"))
                    i = m.end()
                else:
                    out.append(c)
                    i += 1
            elif c == "\n":
                out.append("\n")
                i += 1
                if self.pending:
                    i = self.heredocs(i)
            elif c == ")":
                if nested and depth == 0:
                    return "".join(out), i + 1
                depth = max(0, depth - 1)
                out.append(c)
                i += 1
            else:
                if c == "(":
                    depth += 1
                out.append(c)
                i += 1
        if nested:
            raise Unbalanced("a command substitution never closes")
        return "".join(out), i


def first_words(text):
    t = DEF.sub(" ", text)
    for seg in SEPS.split(t):
        w = seg.strip()
        while True:
            m = LEAD.match(w) or ASSIGN.match(w)
            if not m:
                break
            w = w[m.end():].lstrip()
        m = WORD.match(w)
        if m and (m.end() == len(w) or w[m.end()] in " \t"):
            yield m.group(0)


def bodies(code):
    """(name, body) for every function definition, by brace matching on the cleaned code."""
    out = []
    for m in DEF.finditer(code):
        i = m.end()
        if i >= len(code) or code[i] not in "{(":
            continue
        op, cl = ("{", "}") if code[i] == "{" else ("(", ")")
        depth, j = 0, i
        while j < len(code):
            if code[j] == op:
                depth += 1
            elif code[j] == cl:
                depth -= 1
                if depth == 0:
                    break
            j += 1
        out.append((m.group(1) or m.group(2), code[i + 1:j]))
    return out


def lex(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        text = f.read()
    lx = Lexer(text)
    try:
        code, _ = lx.code(0, False)
    except Unbalanced as e:
        sys.exit(f"{path}: cannot count, the lexer lost the quoting state: {e}")
    return text, lx, code


def iso_count(path):
    """Occurrences of RESTACT_ISOLATION=process outside comments and heredoc bodies (quotes included)."""
    text, lx, _ = lex(path)
    return sum(1 for m in ISO.finditer(text) if not any(a <= m.start() < b for a, b in lx.skipped))


def count(path, extra):
    _, _, code = lex(path)
    helpers = {"ok", "bad"} | set(extra)
    fns = bodies(code)
    changed = True
    while changed:
        changed = False
        for name, body in fns:
            if name not in helpers and any(w in helpers for w in first_words(body)):
                helpers.add(name)
                changed = True
    return sum(1 for w in first_words(code) if w in helpers)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: suite-sites.py [--iso] FILE [EXTRA_ROOT ...]")
    if sys.argv[1] == "--iso":
        print(iso_count(sys.argv[2]))
        sys.exit(0)
    print(count(sys.argv[1], sys.argv[2:]))
