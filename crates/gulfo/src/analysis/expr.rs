//! The expression language (ANALYSIS §6): tokens, a Pratt parser and the syntax tree.

use crate::error::{Error, Result};

use super::err;

/// A byte offset in the expression text.
pub type Pos = usize;

#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::FloorDiv => "//",
            BinOp::Mod => "%",
            BinOp::Eq => "=",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::And => "and",
            BinOp::Or => "or",
        }
    }

    pub fn is_compare(self) -> bool {
        matches!(self, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
    }
}

/// One condition of a selector `x[name = v, ...]`: a name (or a parameter giving one) and
/// the values it keeps.
#[derive(Clone, Debug, PartialEq)]
pub struct Selector {
    pub name: Name,
    pub cond: SelCond,
    pub pos: Pos,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Name {
    Plain(String),
    Param(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelCond {
    Eq(Expr),
    In(Vec<Expr>),
    Between(Expr, Expr),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Lit(Lit, Pos),
    /// `$name` or `${a.b.c}`.
    Param(Vec<String>, Pos),
    Name(String, Pos),
    /// `axis.year`, `catalog.scenario`.
    Dotted(String, String, Pos),
    Neg(Box<Expr>, Pos),
    Not(Box<Expr>, Pos),
    Bin(BinOp, Box<Expr>, Box<Expr>, Pos),
    IsNull(Box<Expr>, bool, Pos),
    In(Box<Expr>, Vec<Expr>, bool, Pos),
    Between(Box<Expr>, Box<Expr>, Box<Expr>, bool, Pos),
    Call(String, Vec<Expr>, Pos),
    Cast(Box<Expr>, String, Pos),
    Case(Vec<(Expr, Expr)>, Option<Box<Expr>>, Pos),
    Select(String, Vec<Selector>, Pos),
}

impl Expr {
    pub fn pos(&self) -> Pos {
        match self {
            Expr::Lit(_, p)
            | Expr::Param(_, p)
            | Expr::Name(_, p)
            | Expr::Dotted(_, _, p)
            | Expr::Neg(_, p)
            | Expr::Not(_, p)
            | Expr::Bin(_, _, _, p)
            | Expr::IsNull(_, _, p)
            | Expr::In(_, _, _, p)
            | Expr::Between(_, _, _, _, p)
            | Expr::Call(_, _, p)
            | Expr::Cast(_, _, p)
            | Expr::Case(_, _, p)
            | Expr::Select(_, _, p) => *p,
        }
    }
}

impl Expr {
    /// Call `f` on this expression and every expression inside it, outside in, left to right.
    pub fn walk(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        match self {
            Expr::Lit(..) | Expr::Param(..) | Expr::Name(..) | Expr::Dotted(..) | Expr::Select(..) => {}
            Expr::Neg(a, _) | Expr::Not(a, _) | Expr::IsNull(a, _, _) | Expr::Cast(a, _, _) => a.walk(f),
            Expr::Bin(_, a, b, _) => {
                a.walk(f);
                b.walk(f);
            }
            Expr::In(a, v, _, _) => {
                a.walk(f);
                v.iter().for_each(|x| x.walk(f));
            }
            Expr::Between(a, b, c, _, _) => {
                a.walk(f);
                b.walk(f);
                c.walk(f);
            }
            Expr::Call(_, v, _) => v.iter().for_each(|x| x.walk(f)),
            Expr::Case(arms, other, _) => {
                for (c, v) in arms {
                    c.walk(f);
                    v.walk(f);
                }
                if let Some(o) = other {
                    o.walk(f);
                }
            }
        }
    }
}

pub const KEYWORDS: [&str; 16] =
    ["and", "or", "not", "in", "between", "is", "null", "true", "false", "case", "when", "then", "else", "end", "as", "cast"];

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Int(u64),
    Float(f64),
    Str(String),
    /// A bare name or keyword.
    Ident(String),
    /// A double-quoted name: never a keyword.
    Quoted(String),
    Param(Vec<String>),
    Sym(&'static str),
    End,
}

/// The tokens of `src`, with their byte offsets.
fn lex(src: &str) -> Result<Vec<(Tok, Pos)>> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    let fail = |p: Pos, m: &str| -> Error { err(format!("{m} at {}", where_(src, p))) };
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        let tok = if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let mut float = false;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i < b.len() && b[i] == b'.' {
                float = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    float = true;
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let text = &src[start..i];
            if float {
                Tok::Float(text.parse().map_err(|_| fail(start, "bad number"))?)
            } else {
                Tok::Int(text.parse().map_err(|_| fail(start, "integer out of range"))?)
            }
        } else if c == b'\'' || c == b'"' {
            let mut s = Vec::new();
            i += 1;
            loop {
                if i >= b.len() {
                    return Err(fail(start, "unterminated string"));
                }
                if b[i] == c {
                    if b.get(i + 1) == Some(&c) {
                        s.push(c);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                s.push(b[i]);
                i += 1;
            }
            let s = String::from_utf8(s).map_err(|_| fail(start, "bad UTF-8"))?;
            if c == b'\'' { Tok::Str(s) } else { Tok::Quoted(s) }
        } else if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            Tok::Ident(src[start..i].into())
        } else if c == b'$' {
            i += 1;
            let braced = b.get(i) == Some(&b'{');
            if braced {
                i += 1;
            }
            let mut path = Vec::new();
            loop {
                let s = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                if s == i || b[s].is_ascii_digit() {
                    return Err(fail(start, "bad parameter name"));
                }
                path.push(src[s..i].to_string());
                if braced && b.get(i) == Some(&b'.') {
                    i += 1;
                    continue;
                }
                break;
            }
            if braced {
                if b.get(i) != Some(&b'}') {
                    return Err(fail(start, "expected '}'"));
                }
                i += 1;
            }
            Tok::Param(path)
        } else {
            const SYMS: [&str; 18] = ["//", "!=", "<>", "<=", ">=", "+", "-", "*", "/", "%", "=", "<", ">", "(", ")", "[", "]", ","];
            let rest = &src[i..];
            let Some(s) = SYMS.iter().find(|s| rest.starts_with(**s)) else {
                return Err(fail(start, &format!("unexpected character {:?}", rest.chars().next().unwrap())));
            };
            i += s.len();
            Tok::Sym(if *s == "<>" { "!=" } else { s })
        };
        // a '.' only joins two names
        if i < b.len() && b[i] == b'.' && matches!(tok, Tok::Ident(_)) {
            out.push((tok, start));
            out.push((Tok::Sym("."), i));
            i += 1;
            continue;
        }
        out.push((tok, start));
    }
    out.push((Tok::End, src.len()));
    Ok(out)
}

/// "line l, column c" of byte offset `p` in `src`, or "position p" for one-line text.
pub fn where_(src: &str, p: Pos) -> String {
    let p = p.min(src.len());
    let before = &src[..p];
    let line = before.matches('\n').count();
    let col = before.rfind('\n').map_or(before.chars().count(), |i| before[i + 1..].chars().count()) + 1;
    if line == 0 && !src.contains('\n') { format!("position {col}") } else { format!("line {}, column {col}", line + 1) }
}

struct P<'a> {
    src: &'a str,
    toks: Vec<(Tok, Pos)>,
    i: usize,
}

/// Parse an expression.
pub fn parse(src: &str) -> Result<Expr> {
    let mut p = P { src, toks: lex(src)?, i: 0 };
    let e = p.expr()?;
    if p.peek() != &Tok::End {
        return Err(p.fail("unexpected token"));
    }
    Ok(e)
}

impl P<'_> {
    fn peek(&self) -> &Tok {
        &self.toks[self.i.min(self.toks.len() - 1)].0
    }

    fn pos(&self) -> Pos {
        self.toks[self.i.min(self.toks.len() - 1)].1
    }

    fn next(&mut self) -> Tok {
        // past the end, peek() keeps giving Tok::End; stepping back with `i -= 1` still works
        let t = self.peek().clone();
        self.i += 1;
        t
    }

    fn fail(&self, m: &str) -> Error {
        let found = match self.peek() {
            Tok::End => "the end".to_string(),
            Tok::Ident(s) => format!("{s:?}"),
            Tok::Sym(s) => format!("{s:?}"),
            _ => "a value".into(),
        };
        err(format!("{m} at {} (found {found})", where_(self.src, self.pos())))
    }

    fn kw(&mut self, k: &str) -> bool {
        if matches!(self.peek(), Tok::Ident(s) if s == k) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn sym(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Tok::Sym(x) if *x == s) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, k: &str) -> Result<()> {
        if self.kw(k) { Ok(()) } else { Err(self.fail(&format!("expected {k:?}"))) }
    }

    fn expect_sym(&mut self, s: &str) -> Result<()> {
        if self.sym(s) { Ok(()) } else { Err(self.fail(&format!("expected {s:?}"))) }
    }

    fn expr(&mut self) -> Result<Expr> {
        let mut l = self.and()?;
        loop {
            let p = self.pos();
            if !self.kw("or") {
                return Ok(l);
            }
            l = Expr::Bin(BinOp::Or, Box::new(l), Box::new(self.and()?), p);
        }
    }

    fn and(&mut self) -> Result<Expr> {
        let mut l = self.not()?;
        loop {
            let p = self.pos();
            if !self.kw("and") {
                return Ok(l);
            }
            l = Expr::Bin(BinOp::And, Box::new(l), Box::new(self.not()?), p);
        }
    }

    fn not(&mut self) -> Result<Expr> {
        let p = self.pos();
        if self.kw("not") {
            return Ok(Expr::Not(Box::new(self.not()?), p));
        }
        self.compare()
    }

    fn compare(&mut self) -> Result<Expr> {
        let l = self.sum()?;
        let p = self.pos();
        for (s, op) in [("=", BinOp::Eq), ("!=", BinOp::Ne), ("<=", BinOp::Le), (">=", BinOp::Ge), ("<", BinOp::Lt), (">", BinOp::Gt)] {
            if self.sym(s) {
                return Ok(Expr::Bin(op, Box::new(l), Box::new(self.sum()?), p));
            }
        }
        if self.kw("is") {
            let neg = self.kw("not");
            self.expect_kw("null")?;
            return Ok(Expr::IsNull(Box::new(l), neg, p));
        }
        let save = self.i;
        let neg = self.kw("not");
        if self.kw("in") {
            return Ok(Expr::In(Box::new(l), self.literal_list()?, neg, p));
        }
        if self.kw("between") {
            let lo = self.sum()?;
            self.expect_kw("and")?;
            let hi = self.sum()?;
            return Ok(Expr::Between(Box::new(l), Box::new(lo), Box::new(hi), neg, p));
        }
        if neg {
            self.i = save;
            return Err(self.fail("expected \"in\" or \"between\" after \"not\""));
        }
        Ok(l)
    }

    /// `(a, b, …)`, or `$name` alone for a parameter whose value is a list.
    fn literal_list(&mut self) -> Result<Vec<Expr>> {
        let p = self.pos();
        if let Tok::Param(v) = self.peek().clone() {
            self.i += 1;
            return Ok(vec![Expr::Param(v, p)]);
        }
        self.expect_sym("(")?;
        let mut v = vec![self.literal()?];
        while self.sym(",") {
            v.push(self.literal()?);
        }
        self.expect_sym(")")?;
        Ok(v)
    }

    /// A literal, a parameter, or a negative number.
    fn literal(&mut self) -> Result<Expr> {
        let p = self.pos();
        let neg = self.sym("-");
        let e = match self.next() {
            Tok::Int(i) => {
                let v = if neg { 0i64.checked_sub_unsigned(i) } else { i64::try_from(i).ok() };
                self.i -= 1;
                let v = v.ok_or_else(|| self.fail("integer out of range"))?;
                self.i += 1;
                Expr::Lit(Lit::Int(v), p)
            }
            Tok::Float(f) => Expr::Lit(Lit::Float(if neg { -f } else { f }), p),
            Tok::Str(s) if !neg => Expr::Lit(Lit::Str(s), p),
            Tok::Param(v) if !neg => Expr::Param(v, p),
            Tok::Ident(k) if !neg && k == "true" => Expr::Lit(Lit::Bool(true), p),
            Tok::Ident(k) if !neg && k == "false" => Expr::Lit(Lit::Bool(false), p),
            Tok::Ident(k) if !neg && k == "null" => Expr::Lit(Lit::Null, p),
            _ => {
                self.i -= 1;
                return Err(self.fail("expected a literal"));
            }
        };
        Ok(e)
    }

    fn sum(&mut self) -> Result<Expr> {
        let mut l = self.product()?;
        loop {
            let p = self.pos();
            let op = if self.sym("+") {
                BinOp::Add
            } else if self.sym("-") {
                BinOp::Sub
            } else {
                return Ok(l);
            };
            l = Expr::Bin(op, Box::new(l), Box::new(self.product()?), p);
        }
    }

    fn product(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        loop {
            let p = self.pos();
            let op = if self.sym("*") {
                BinOp::Mul
            } else if self.sym("//") {
                BinOp::FloorDiv
            } else if self.sym("/") {
                BinOp::Div
            } else if self.sym("%") {
                BinOp::Mod
            } else {
                return Ok(l);
            };
            l = Expr::Bin(op, Box::new(l), Box::new(self.unary()?), p);
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        let p = self.pos();
        if self.sym("-") {
            if *self.peek() == Tok::Int(1 << 63) {
                self.i += 1;
                return Ok(Expr::Lit(Lit::Int(i64::MIN), p));
            }
            let e = self.unary()?;
            // fold a negative literal, so -9223372036854775808 parses
            return Ok(match e {
                Expr::Lit(Lit::Int(i), _) => Expr::Lit(Lit::Int(i.checked_neg().ok_or_else(|| self.fail("integer out of range"))?), p),
                Expr::Lit(Lit::Float(f), _) => Expr::Lit(Lit::Float(-f), p),
                e => Expr::Neg(Box::new(e), p),
            });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr> {
        let p = self.pos();
        let e = self.primary()?;
        if !self.sym("[") {
            return Ok(e);
        }
        let name = match e {
            Expr::Name(n, _) => n,
            _ => {
                self.i -= 1;
                return Err(self.fail("only a name can have a selector"));
            }
        };
        let mut sels = vec![self.selector()?];
        while self.sym(",") {
            sels.push(self.selector()?);
        }
        self.expect_sym("]")?;
        Ok(Expr::Select(name, sels, p))
    }

    fn selector(&mut self) -> Result<Selector> {
        let pos = self.pos();
        let name = match self.next() {
            Tok::Ident(n) if !KEYWORDS.contains(&n.as_str()) => Name::Plain(n),
            Tok::Quoted(n) => Name::Plain(n),
            Tok::Param(v) => Name::Param(v),
            _ => {
                self.i -= 1;
                return Err(self.fail("expected a column or axis name"));
            }
        };
        let cond = if self.sym("=") {
            SelCond::Eq(self.literal()?)
        } else if self.kw("in") {
            SelCond::In(self.literal_list()?)
        } else if self.kw("between") {
            let lo = self.literal()?;
            self.expect_kw("and")?;
            SelCond::Between(lo, self.literal()?)
        } else {
            return Err(self.fail("expected \"=\", \"in\" or \"between\""));
        };
        Ok(Selector { name, cond, pos })
    }

    fn primary(&mut self) -> Result<Expr> {
        let p = self.pos();
        match self.next() {
            Tok::Int(i) => match i64::try_from(i) {
                Ok(v) => Ok(Expr::Lit(Lit::Int(v), p)),
                Err(_) => {
                    self.i -= 1;
                    Err(self.fail("integer out of range"))
                }
            },
            Tok::Float(f) => Ok(Expr::Lit(Lit::Float(f), p)),
            Tok::Str(s) => Ok(Expr::Lit(Lit::Str(s), p)),
            Tok::Param(v) => Ok(Expr::Param(v, p)),
            Tok::Quoted(n) => Ok(Expr::Name(n, p)),
            Tok::Sym("(") => {
                let e = self.expr()?;
                self.expect_sym(")")?;
                Ok(e)
            }
            Tok::Ident(k) => match k.as_str() {
                "true" => Ok(Expr::Lit(Lit::Bool(true), p)),
                "false" => Ok(Expr::Lit(Lit::Bool(false), p)),
                "null" => Ok(Expr::Lit(Lit::Null, p)),
                "case" => {
                    let mut arms = Vec::new();
                    while self.kw("when") {
                        let c = self.expr()?;
                        self.expect_kw("then")?;
                        arms.push((c, self.expr()?));
                    }
                    if arms.is_empty() {
                        return Err(self.fail("expected \"when\""));
                    }
                    let other = if self.kw("else") { Some(Box::new(self.expr()?)) } else { None };
                    self.expect_kw("end")?;
                    Ok(Expr::Case(arms, other, p))
                }
                "cast" => {
                    self.expect_sym("(")?;
                    let e = self.expr()?;
                    self.expect_kw("as")?;
                    let t = match self.next() {
                        Tok::Ident(t) => t,
                        _ => {
                            self.i -= 1;
                            return Err(self.fail("expected a type name"));
                        }
                    };
                    self.expect_sym(")")?;
                    Ok(Expr::Cast(Box::new(e), t, p))
                }
                k if KEYWORDS.contains(&k) => {
                    self.i -= 1;
                    Err(self.fail("unexpected keyword"))
                }
                _ => {
                    if self.sym("(") {
                        let mut args = Vec::new();
                        if !self.sym(")") {
                            args.push(self.expr()?);
                            while self.sym(",") {
                                args.push(self.expr()?);
                            }
                            self.expect_sym(")")?;
                        }
                        return Ok(Expr::Call(k, args, p));
                    }
                    if self.sym(".") {
                        return match self.next() {
                            Tok::Ident(m) | Tok::Quoted(m) => Ok(Expr::Dotted(k, m, p)),
                            _ => {
                                self.i -= 1;
                                Err(self.fail("expected a name after '.'"))
                            }
                        };
                    }
                    Ok(Expr::Name(k, p))
                }
            },
            _ => {
                self.i -= 1;
                Err(self.fail("expected an expression"))
            }
        }
    }
}

/// An expression as hashed (ANALYSIS §1.3): comments removed and runs of whitespace outside
/// string literals and quoted names collapsed to one space, trimmed.
pub fn normalize(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut space = false;
    while i < b.len() {
        let c = b[i];
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            space = true;
            continue;
        }
        if c.is_ascii_whitespace() {
            space = true;
            i += 1;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        if c == b'\'' || c == b'"' {
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == c {
                    if b.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&src[start..i]);
            continue;
        }
        let start = i;
        i += 1;
        while i < b.len() && !b[i].is_ascii() {
            i += 1;
        }
        out.push_str(&src[start..i]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        let e = parse("a + b * -c > 2 and not d is null or e in (1, 2)").unwrap();
        let Expr::Bin(BinOp::Or, l, r, _) = e else { panic!() };
        assert!(matches!(*r, Expr::In(_, ref v, false, _) if v.len() == 2));
        let Expr::Bin(BinOp::And, cmp, not, _) = *l else { panic!() };
        assert!(matches!(*not, Expr::Not(ref x, _) if matches!(**x, Expr::IsNull(_, false, _))));
        let Expr::Bin(BinOp::Gt, sum, _, _) = *cmp else { panic!() };
        let Expr::Bin(BinOp::Add, _, prod, _) = *sum else { panic!() };
        assert!(matches!(*prod, Expr::Bin(BinOp::Mul, _, ref n, _) if matches!(**n, Expr::Neg(..))));
    }

    #[test]
    fn forms() {
        let e = parse("case when x[year = 2030, \"run-id\" in ('a', 'b')] between 1 and 2 then axis.year else -9223372036854775808 end")
            .unwrap();
        let Expr::Case(arms, Some(other), _) = e else { panic!() };
        assert_eq!(*other, Expr::Lit(Lit::Int(i64::MIN), 85));
        let Expr::Between(x, _, _, false, _) = &arms[0].0 else { panic!() };
        let Expr::Select(n, sels, _) = &**x else { panic!() };
        assert_eq!(n, "x");
        assert_eq!(sels[1].name, Name::Plain("run-id".into()));
        assert!(matches!(arms[0].1, Expr::Dotted(ref a, ref b, _) if a == "axis" && b == "year"));
        assert!(matches!(parse("cast(x as int16) // 2 % 3").unwrap(), Expr::Bin(BinOp::Mod, ..)));
        assert!(
            matches!(parse("x[$dim = ${data.attrs.year}]").unwrap(), Expr::Select(_, ref s, _) if s[0].name == Name::Param(vec!["dim".into()]))
        );
        assert_eq!(parse("'it''s'").unwrap(), Expr::Lit(Lit::Str("it's".into()), 0));
        assert_eq!(parse("1e3 -- comment\n").unwrap(), Expr::Lit(Lit::Float(1000.0), 0));
    }

    #[test]
    fn errors() {
        for (src, msg) in [
            ("a +", "expected an expression at position 4"),
            ("case end", "expected \"when\""),
            ("a not b", "expected \"in\" or \"between\""),
            ("(a", "expected \")\""),
            ("a\n  # b", "line 2, column 3"),
            ("f(1)[x = 1]", "only a name"),
            ("x in (y)", "expected a literal"),
        ] {
            let e = parse(src).unwrap_err().to_string();
            assert!(e.contains(msg), "{src:?}: {e}");
        }
    }

    #[test]
    fn normalized() {
        assert_eq!(normalize("  a  +\n b -- c\n  -- d\n * 'x  y'  "), "a + b * 'x  y'");
        assert_eq!(normalize("a--b"), "a");
    }
}
