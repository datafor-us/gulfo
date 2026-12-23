//! Type checking (ANALYSIS §6.3) and vectorized evaluation of expressions, with missing
//! values as SQL nulls (§6.2).

use std::borrow::Cow;
use std::sync::Arc;

use crate::data::DType;
use crate::error::Result;

use super::err;
use super::expr::{BinOp, Expr, Lit, Pos, Selector, where_};
use super::value::{Arr, Col, Ty, V, broadcast_index, civil_from_days, days_from_civil, parse_date, parse_timestamp, union_shape};

/// A name resolved by a scope: the index of a value the caller provides when evaluating,
/// and its type.
#[derive(Clone, Copy, Debug)]
pub struct Leaf {
    pub index: usize,
    pub ty: Ty,
}

/// What names mean in an expression.
pub trait Scope {
    /// A bare name; None when it isn't defined.
    fn name(&mut self, name: &str) -> Result<Option<Leaf>>;
    /// `a.b`.
    fn dotted(&mut self, a: &str, b: &str) -> Result<Option<Leaf>>;
    /// `name[selectors]`.
    fn select(&mut self, _name: &str, _sels: &[Selector], _pos: Pos) -> Result<Leaf> {
        Err(err("selectors can only be used on operands"))
    }
    /// The value of a parameter: `$name` or `${a.b}`.
    fn param(&self, path: &[String]) -> Result<Lit>;
    /// The values of a parameter used in an `in` list: a list parameter gives each of its
    /// values, any other parameter its one value.
    fn param_items(&self, path: &[String]) -> Result<Vec<Lit>> {
        Ok(vec![self.param(path)?])
    }
    /// A function this scope defines (such as `duration(axis)`), as a leaf.
    fn function(&mut self, _name: &str, _args: &[Expr]) -> Result<Option<Leaf>> {
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Func {
    Abs,
    Floor,
    Ceil,
    Sqrt,
    Exp,
    Ln,
    Log10,
    Round,
    Pow,
    Min,
    Max,
    Year,
    Month,
    Day,
    Doy,
    MonthStart,
    YearStart,
    Truncate,
    WaterYear,
}

#[derive(Clone, Debug)]
pub enum Node {
    Leaf(usize),
    Let(usize),
    /// One value.
    Lit(Col),
    /// Conversion to the node's type.
    Promote(Box<Typed>),
    Neg(Box<Typed>),
    Not(Box<Typed>),
    Arith(BinOp, Box<Typed>, Box<Typed>),
    Cmp(BinOp, Box<Typed>, Box<Typed>),
    And(Box<Typed>, Box<Typed>),
    Or(Box<Typed>, Box<Typed>),
    IsNull(Box<Typed>, bool),
    /// `x [not] in (...)` of int or float literals of `x`'s type: the `=`s ored together.
    In(Box<Typed>, Col, bool),
    /// A function, with constant arguments (decimals, a unit, a month) after the values.
    Func(Func, Vec<Typed>, Vec<i64>),
    Cast(Box<Typed>, DType),
    Case(Vec<(Typed, Typed)>, Option<Box<Typed>>),
    Coalesce(Vec<Typed>),
    Where(Box<Typed>, Box<Typed>, Option<Box<Typed>>),
}

/// A type-checked expression.
#[derive(Clone, Debug)]
pub struct Typed {
    pub node: Node,
    pub ty: Ty,
    pub pos: Pos,
}

/// A bound expression with its `let` bindings, evaluated in order.
#[derive(Clone, Debug)]
pub struct Program {
    pub lets: Vec<Typed>,
    pub body: Typed,
}

/// Type-check `lets` and `body` (sources) in `scope`.
pub fn bind(lets: &[(String, String)], body: &str, scope: &mut dyn Scope) -> Result<Program> {
    let mut names: Vec<(String, Ty)> = Vec::new();
    let mut out = Vec::new();
    for (name, src) in lets {
        let e = super::expr::parse(src).map_err(|e| err(format!("in let {name:?}: {e}")))?;
        let t = Binder { src, scope, lets: &names }.bind(&e).map_err(|e| err(format!("in let {name:?}: {e}")))?;
        names.push((name.clone(), t.ty));
        out.push(t);
    }
    let e = super::expr::parse(body)?;
    let body = Binder { src: body, scope, lets: &names }.bind(&e)?;
    Ok(Program { lets: out, body })
}

/// Type-check one expression.
pub fn bind_expr(src: &str, scope: &mut dyn Scope) -> Result<Typed> {
    Ok(bind(&[], src, scope)?.body)
}

struct Binder<'a> {
    src: &'a str,
    scope: &'a mut dyn Scope,
    lets: &'a [(String, Ty)],
}

fn lit_col(l: &Lit) -> Col {
    let arr = match l {
        Lit::Null => Arr::Null(1),
        Lit::Bool(b) => Arr::Bool(vec![*b]),
        Lit::Int(i) => Arr::Int(vec![*i]),
        Lit::Float(f) => Arr::Float(vec![*f]),
        Lit::Str(s) => Arr::Str(vec![Arc::from(s.as_str())]),
    };
    Col::new(arr, None)
}

fn typed(node: Node, ty: Ty, pos: Pos) -> Typed {
    Typed { node, ty, pos }
}

impl Binder<'_> {
    fn fail(&self, pos: Pos, m: impl std::fmt::Display) -> crate::Error {
        err(format!("{m} at {}", where_(self.src, pos)))
    }

    /// `t` converted to `ty` (which `Ty::unify` allows); string literals become dates or
    /// timestamps.
    fn promote(&self, t: Typed, ty: Ty) -> Result<Typed> {
        if t.ty == ty {
            return Ok(t);
        }
        if let (Node::Lit(c), Ty::Str, Ty::Date | Ty::Ts(_)) = (&t.node, t.ty, ty) {
            let Arr::Str(s) = &c.arr else { unreachable!() };
            let arr = match ty {
                Ty::Date => parse_date(&s[0]).map(|d| Arr::Date(vec![d as i32])),
                Ty::Ts(u) => parse_timestamp(&s[0], u).map(|v| Arr::Ts(vec![v], u)),
                _ => None,
            };
            let arr = arr.ok_or_else(|| {
                self.fail(t.pos, format!("{:?} is not an ISO 8601 {}", &*s[0], if ty == Ty::Date { "date" } else { "timestamp" }))
            })?;
            return Ok(typed(Node::Lit(Col::new(arr, None)), ty, t.pos));
        }
        let ok = matches!(
            (t.ty, ty),
            (Ty::Null, _) | (Ty::Bool, Ty::Int | Ty::Float) | (Ty::Int, Ty::Float) | (Ty::Date, Ty::Ts(_)) | (Ty::Ts(_), Ty::Ts(_))
        );
        if !ok {
            return Err(self.fail(t.pos, format!("can't use a {} value as {}", t.ty.name(), ty.name())));
        }
        let pos = t.pos;
        Ok(typed(Node::Promote(Box::new(t)), ty, pos))
    }

    /// The common type of values for `case`, `coalesce` and `where`.
    fn unify_all(&self, ts: Vec<Typed>, pos: Pos) -> Result<(Vec<Typed>, Ty)> {
        let mut ty = Ty::Null;
        for t in &ts {
            // a string literal next to dates takes their type
            if t.ty == Ty::Str && matches!(ty, Ty::Date | Ty::Ts(_)) && matches!(t.node, Node::Lit(_)) {
                continue;
            }
            ty = Ty::unify(ty, t.ty).ok_or_else(|| self.fail(pos, format!("can't mix {} and {} values", ty.name(), t.ty.name())))?;
        }
        let ts = ts.into_iter().map(|t| self.promote(t, ty)).collect::<Result<_>>()?;
        Ok((ts, ty))
    }

    fn numeric(&self, t: &Typed, what: &str) -> Result<()> {
        if t.ty.is_numeric() { Ok(()) } else { Err(self.fail(t.pos, format!("{what} needs a number, not a {} value", t.ty.name()))) }
    }

    fn boolean(&self, t: Typed) -> Result<Typed> {
        match t.ty {
            Ty::Bool => Ok(t),
            Ty::Null => self.promote(t, Ty::Bool),
            ty => Err(self.fail(t.pos, format!("expected a bool, not a {} value", ty.name()))),
        }
    }

    fn constant(&mut self, e: &Expr) -> Result<Lit> {
        match e {
            Expr::Lit(l, _) => Ok(l.clone()),
            Expr::Param(p, pos) => self.scope.param(p).map_err(|m| self.fail(*pos, m)),
            Expr::Neg(x, _) => match self.constant(x)? {
                Lit::Int(i) => Ok(Lit::Int(-i)),
                Lit::Float(f) => Ok(Lit::Float(-f)),
                _ => Err(self.fail(e.pos(), "expected a number")),
            },
            _ => Err(self.fail(e.pos(), "expected a constant")),
        }
    }

    fn bind(&mut self, e: &Expr) -> Result<Typed> {
        let pos = e.pos();
        Ok(match e {
            Expr::Lit(l, _) => {
                let c = lit_col(l);
                let ty = c.arr.ty();
                typed(Node::Lit(c), ty, pos)
            }
            Expr::Param(p, _) => {
                let l = self.scope.param(p).map_err(|m| self.fail(pos, m))?;
                let c = lit_col(&l);
                let ty = c.arr.ty();
                typed(Node::Lit(c), ty, pos)
            }
            Expr::Name(n, _) => {
                if let Some(i) = self.lets.iter().rposition(|(m, _)| m == n) {
                    return Ok(typed(Node::Let(i), self.lets[i].1, pos));
                }
                let leaf =
                    self.scope.name(n).map_err(|m| self.fail(pos, m))?.ok_or_else(|| self.fail(pos, format!("undefined name {n:?}")))?;
                typed(Node::Leaf(leaf.index), leaf.ty, pos)
            }
            Expr::Dotted(a, b, _) => {
                let leaf = self
                    .scope
                    .dotted(a, b)
                    .map_err(|m| self.fail(pos, m))?
                    .ok_or_else(|| self.fail(pos, format!("undefined name {a}.{b}")))?;
                typed(Node::Leaf(leaf.index), leaf.ty, pos)
            }
            Expr::Select(n, sels, _) => {
                let leaf = self.scope.select(n, sels, pos).map_err(|m| self.fail(pos, m))?;
                typed(Node::Leaf(leaf.index), leaf.ty, pos)
            }
            Expr::Neg(x, _) => {
                let x = self.bind(x)?;
                self.numeric(&x, "-")?;
                let ty = if x.ty == Ty::Float { Ty::Float } else { Ty::Int };
                let x = self.promote(x, ty)?;
                typed(Node::Neg(Box::new(x)), ty, pos)
            }
            Expr::Not(x, _) => {
                let x = self.bind(x)?;
                typed(Node::Not(Box::new(self.boolean(x)?)), Ty::Bool, pos)
            }
            Expr::Bin(op, a, b, _) => {
                let (a, b) = (self.bind(a)?, self.bind(b)?);
                self.binary(*op, a, b, pos)?
            }
            Expr::IsNull(x, neg, _) => typed(Node::IsNull(Box::new(self.bind(x)?), *neg), Ty::Bool, pos),
            Expr::In(x, items, neg, _) => {
                let x = self.bind(x)?;
                let mut consts = Vec::new();
                for it in items {
                    match it {
                        Expr::Param(p, ppos) => {
                            for l in self.scope.param_items(p).map_err(|m| self.fail(*ppos, m))? {
                                consts.push((l, *ppos));
                            }
                        }
                        _ => consts.push((self.constant(it)?, it.pos())),
                    }
                }
                let lits: Vec<Col> = consts.iter().map(|(c, _)| lit_col(c)).collect();
                let set = match x.ty {
                    Ty::Int => lits
                        .iter()
                        .map(|c| if let Arr::Int(v) = &c.arr { Some(v[0]) } else { None })
                        .collect::<Option<Vec<_>>>()
                        .map(Arr::Int),
                    Ty::Float => lits
                        .iter()
                        .map(|c| if let Arr::Float(v) = &c.arr { Some(v[0]) } else { None })
                        .collect::<Option<Vec<_>>>()
                        .map(Arr::Float),
                    _ => None,
                };
                if let Some(set) = set.filter(|_| !consts.is_empty()) {
                    return Ok(typed(Node::In(Box::new(x), Col::new(set, None), *neg), Ty::Bool, pos));
                }
                let mut acc: Option<Typed> = None;
                for (c, cpos) in &consts {
                    let l = typed(Node::Lit(lit_col(c)), lit_col(c).arr.ty(), *cpos);
                    let eq = self.binary(BinOp::Eq, x.clone(), l, pos)?;
                    acc = Some(match acc {
                        None => eq,
                        Some(a) => typed(Node::Or(Box::new(a), Box::new(eq)), Ty::Bool, pos),
                    });
                }
                let t = acc.unwrap();
                if *neg { typed(Node::Not(Box::new(t)), Ty::Bool, pos) } else { t }
            }
            Expr::Between(x, lo, hi, neg, _) => {
                let x = self.bind(x)?;
                let (lo, hi) = (self.bind(lo)?, self.bind(hi)?);
                let a = self.binary(BinOp::Ge, x.clone(), lo, pos)?;
                let b = self.binary(BinOp::Le, x, hi, pos)?;
                let t = typed(Node::And(Box::new(a), Box::new(b)), Ty::Bool, pos);
                if *neg { typed(Node::Not(Box::new(t)), Ty::Bool, pos) } else { t }
            }
            Expr::Cast(x, t, _) => {
                let x = self.bind(x)?;
                self.numeric(&x, "cast")?;
                let dtype = DType::parse(t).map_err(|_| self.fail(pos, format!("unknown type {t:?}")))?;
                let ty = Ty::of_dtype(dtype);
                typed(Node::Cast(Box::new(x), dtype), ty, pos)
            }
            Expr::Case(arms, other, _) => {
                let mut conds = Vec::new();
                let mut vals = Vec::new();
                for (c, v) in arms {
                    let c = self.bind(c)?;
                    conds.push(self.boolean(c)?);
                    vals.push(self.bind(v)?);
                }
                if let Some(o) = other {
                    vals.push(self.bind(o)?);
                }
                let (mut vals, ty) = self.unify_all(vals, pos)?;
                let other = if other.is_some() { Some(Box::new(vals.pop().unwrap())) } else { None };
                typed(Node::Case(conds.into_iter().zip(vals).collect(), other), ty, pos)
            }
            Expr::Call(name, args, _) => self.call(name, args, pos)?,
        })
    }

    fn binary(&mut self, op: BinOp, a: Typed, b: Typed, pos: Pos) -> Result<Typed> {
        match op {
            BinOp::And | BinOp::Or => {
                let (a, b) = (self.boolean(a)?, self.boolean(b)?);
                let n = if op == BinOp::And { Node::And(Box::new(a), Box::new(b)) } else { Node::Or(Box::new(a), Box::new(b)) };
                Ok(typed(n, Ty::Bool, pos))
            }
            _ if op.is_compare() => {
                // string literals compare with dates as dates
                let (a, b) = match (a.ty, b.ty) {
                    (Ty::Date | Ty::Ts(_), Ty::Str) => {
                        let ty = a.ty;
                        (a, self.promote(b, ty)?)
                    }
                    (Ty::Str, Ty::Date | Ty::Ts(_)) => {
                        let ty = b.ty;
                        (self.promote(a, ty)?, b)
                    }
                    _ => (a, b),
                };
                let (a, b) = match (a.ty, b.ty) {
                    // int against float compares exactly, without conversion
                    (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => (a, b),
                    (Ty::Bool, Ty::Float) => (self.promote(a, Ty::Int)?, b),
                    (Ty::Float, Ty::Bool) => {
                        let b = self.promote(b, Ty::Int)?;
                        (a, b)
                    }
                    (x, y) => {
                        let ty = Ty::unify(x, y).ok_or_else(|| self.fail(pos, format!("can't compare {} with {}", x.name(), y.name())))?;
                        let ty = if ty == Ty::Null { Ty::Bool } else { ty };
                        (self.promote(a, ty)?, self.promote(b, ty)?)
                    }
                };
                Ok(typed(Node::Cmp(op, Box::new(a), Box::new(b)), Ty::Bool, pos))
            }
            _ => {
                if op == BinOp::Sub && a.ty == Ty::Date && b.ty == Ty::Date {
                    return Ok(typed(Node::Arith(op, Box::new(a), Box::new(b)), Ty::Int, pos));
                }
                self.numeric(&a, op.symbol())?;
                self.numeric(&b, op.symbol())?;
                let ty = if op == BinOp::Div || a.ty == Ty::Float || b.ty == Ty::Float { Ty::Float } else { Ty::Int };
                let (a, b) = (self.promote(a, ty)?, self.promote(b, ty)?);
                Ok(typed(Node::Arith(op, Box::new(a), Box::new(b)), ty, pos))
            }
        }
    }

    fn call(&mut self, name: &str, args: &[Expr], pos: Pos) -> Result<Typed> {
        if let Some(leaf) = self.scope.function(name, args).map_err(|m| self.fail(pos, m))? {
            return Ok(typed(Node::Leaf(leaf.index), leaf.ty, pos));
        }
        let arity = |lo: usize, hi: usize| -> Result<()> {
            if args.len() < lo || args.len() > hi {
                let n = if lo == hi {
                    format!("{lo}")
                } else if hi == usize::MAX {
                    format!("at least {lo}")
                } else {
                    format!("{lo} or {hi}")
                };
                return Err(err(format!("{name}() takes {n} arguments, not {} at {}", args.len(), where_(self.src, pos))));
            }
            Ok(())
        };
        let unary_math = |f| -> Option<Func> { Some(f) };
        let f = match name {
            "abs" => unary_math(Func::Abs),
            "floor" => unary_math(Func::Floor),
            "ceil" => unary_math(Func::Ceil),
            "sqrt" => unary_math(Func::Sqrt),
            "exp" => unary_math(Func::Exp),
            "ln" => unary_math(Func::Ln),
            "log10" => unary_math(Func::Log10),
            _ => None,
        };
        if let Some(f) = f {
            arity(1, 1)?;
            let x = self.bind(&args[0])?;
            self.numeric(&x, name)?;
            let ty = match (f, x.ty) {
                (Func::Abs | Func::Floor | Func::Ceil, Ty::Float) => Ty::Float,
                (Func::Abs | Func::Floor | Func::Ceil, _) => Ty::Int,
                _ => Ty::Float,
            };
            let x = self.promote(x, ty)?;
            return Ok(typed(Node::Func(f, vec![x], vec![]), ty, pos));
        }
        Ok(match name {
            "round" => {
                arity(1, 2)?;
                let x = self.bind(&args[0])?;
                self.numeric(&x, name)?;
                let d = match args.get(1) {
                    Some(a) => match self.constant(a)? {
                        Lit::Int(d) => d,
                        _ => return Err(self.fail(a.pos(), "round() takes an integer number of decimals")),
                    },
                    None => 0,
                };
                let ty = if x.ty == Ty::Float { Ty::Float } else { Ty::Int };
                let x = self.promote(x, ty)?;
                typed(Node::Func(Func::Round, vec![x], vec![d]), ty, pos)
            }
            "pow" => {
                arity(2, 2)?;
                let (a, b) = (self.bind(&args[0])?, self.bind(&args[1])?);
                self.numeric(&a, name)?;
                self.numeric(&b, name)?;
                typed(Node::Func(Func::Pow, vec![self.promote(a, Ty::Float)?, self.promote(b, Ty::Float)?], vec![]), Ty::Float, pos)
            }
            "min" | "max" | "clamp" => {
                if name == "clamp" {
                    arity(3, 3)?
                } else {
                    arity(1, usize::MAX)?
                }
                let xs = args.iter().map(|a| self.bind(a)).collect::<Result<Vec<_>>>()?;
                for x in &xs {
                    self.numeric(x, name)?;
                }
                let (mut xs, ty) = self.unify_all(xs, pos)?;
                let ty = if ty == Ty::Null || ty == Ty::Bool { Ty::Int } else { ty };
                xs = xs.into_iter().map(|x| self.promote(x, ty)).collect::<Result<_>>()?;
                if name == "clamp" {
                    let hi = xs.pop().unwrap();
                    let lo = xs.pop().unwrap();
                    let x = xs.pop().unwrap();
                    let inner = typed(Node::Func(Func::Max, vec![x, lo], vec![]), ty, pos);
                    typed(Node::Func(Func::Min, vec![inner, hi], vec![]), ty, pos)
                } else {
                    typed(Node::Func(if name == "min" { Func::Min } else { Func::Max }, xs, vec![]), ty, pos)
                }
            }
            "coalesce" => {
                arity(1, usize::MAX)?;
                let xs = args.iter().map(|a| self.bind(a)).collect::<Result<Vec<_>>>()?;
                let (xs, ty) = self.unify_all(xs, pos)?;
                typed(Node::Coalesce(xs), ty, pos)
            }
            "where" => {
                arity(2, 3)?;
                let c = self.bind(&args[0])?;
                let c = self.boolean(c)?;
                let vals = args[1..].iter().map(|a| self.bind(a)).collect::<Result<Vec<_>>>()?;
                let (mut vals, ty) = self.unify_all(vals, pos)?;
                let y = if vals.len() == 2 { Some(Box::new(vals.pop().unwrap())) } else { None };
                typed(Node::Where(Box::new(c), Box::new(vals.pop().unwrap()), y), ty, pos)
            }
            "year" | "month" | "day" | "doy" | "month_start" | "year_start" | "truncate" | "water_year" => {
                let two = matches!(name, "truncate" | "water_year");
                arity(1 + two as usize, 1 + two as usize)?;
                let t = self.bind(&args[0])?;
                if !matches!(t.ty, Ty::Date | Ty::Ts(_) | Ty::Null) {
                    return Err(self.fail(t.pos, format!("{name}() needs a date or timestamp, not a {} value", t.ty.name())));
                }
                let to = if t.ty == Ty::Null { Ty::Date } else { t.ty };
                let t = self.promote(t, to)?;
                let (f, ty, k) = match name {
                    "year" => (Func::Year, Ty::Int, vec![]),
                    "month" => (Func::Month, Ty::Int, vec![]),
                    "day" => (Func::Day, Ty::Int, vec![]),
                    "doy" => (Func::Doy, Ty::Int, vec![]),
                    "month_start" => (Func::MonthStart, Ty::Date, vec![]),
                    "year_start" => (Func::YearStart, Ty::Date, vec![]),
                    "truncate" => {
                        let unit = match self.constant(&args[1])? {
                            Lit::Str(s) => match s.as_str() {
                                "week" => 0,
                                "month" => 1,
                                "quarter" => 3,
                                "year" => 12,
                                _ => {
                                    return Err(
                                        self.fail(args[1].pos(), format!("unknown unit {s:?}: use 'week', 'month', 'quarter' or 'year'"))
                                    );
                                }
                            },
                            _ => return Err(self.fail(args[1].pos(), "truncate() takes a unit string")),
                        };
                        (Func::Truncate, Ty::Date, vec![unit])
                    }
                    _ => {
                        let m = match self.constant(&args[1])? {
                            Lit::Int(m) if (1..=12).contains(&m) => m,
                            _ => return Err(self.fail(args[1].pos(), "water_year() takes a month from 1 to 12")),
                        };
                        (Func::WaterYear, Ty::Int, vec![m])
                    }
                };
                typed(Node::Func(f, vec![t], k), ty, pos)
            }
            _ => return Err(self.fail(pos, format!("unknown function {name:?}"))),
        })
    }
}

// ---------------------------------------------------------------------------------------
// evaluation
// ---------------------------------------------------------------------------------------

/// Evaluate a program with leaf values `leaves` (each with a shape of `ndim` dims).
pub fn eval(p: &Program, leaves: &[V], ndim: usize) -> Result<V> {
    let mut lets: Vec<V> = Vec::with_capacity(p.lets.len());
    for t in &p.lets {
        let v = Ev { leaves, lets: &lets, ndim }.eval(t)?;
        lets.push(v);
    }
    Ev { leaves, lets: &lets, ndim }.eval(&p.body)
}

struct Ev<'a> {
    leaves: &'a [V],
    lets: &'a [V],
    ndim: usize,
}

fn and_valid(a: &Option<Vec<bool>>, b: &Option<Vec<bool>>) -> Option<Vec<bool>> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.iter().zip(y).map(|(p, q)| *p && *q).collect()),
        (Some(x), None) | (None, Some(x)) => Some(x.clone()),
        (None, None) => None,
    }
}

/// `v`'s column broadcast to `shape`, still borrowed if it has that shape already, or if it has
/// one element and `one` allows that (see `zip2`).
fn fit<'a>(v: Cow<'a, V>, shape: &[usize], one: bool) -> Cow<'a, Col> {
    if v.shape == shape || (one && v.col.len() == 1) {
        match v {
            Cow::Borrowed(v) => Cow::Borrowed(&v.col),
            Cow::Owned(v) => Cow::Owned(v.col),
        }
    } else {
        Cow::Owned(v.into_owned().broadcast(shape))
    }
}

/// `f` over two columns of one length, or of which one has a single element.
fn zip2<A, B, R>(x: &[A], y: &[B], f: impl Fn(&A, &B) -> R) -> Vec<R> {
    match (x.len(), y.len()) {
        (1, n) if n != 1 => y.iter().map(|q| f(&x[0], q)).collect(),
        (n, 1) if n != 1 => x.iter().map(|p| f(p, &y[0])).collect(),
        _ => x.iter().zip(y).map(|(p, q)| f(p, q)).collect(),
    }
}

/// The validity of `n` elements combining `a` and `b`, either of which may have one element.
fn valid_n(a: &Col, b: &Col, n: usize) -> Option<Vec<bool>> {
    let one = |c: &Col, other: &Col| if c.is_valid(0) { other.valid.clone() } else { Some(vec![false; n]) };
    match (a.len(), b.len()) {
        (1, m) if m != 1 => one(a, b),
        (m, 1) if m != 1 => one(b, a),
        _ => and_valid(&a.valid, &b.valid),
    }
}

fn overflow() -> crate::Error {
    err("integer overflow")
}

/// Float results: NaN is missing.
fn float_col(v: Vec<f64>, valid: Option<Vec<bool>>) -> Col {
    if v.iter().any(|x| x.is_nan()) {
        let mut ok = valid.unwrap_or_else(|| vec![true; v.len()]);
        for (o, x) in ok.iter_mut().zip(&v) {
            *o &= !x.is_nan();
        }
        Col::new(Arr::Float(v), Some(ok))
    } else {
        Col::new(Arr::Float(v), valid)
    }
}

/// `a // b` for floats, as Python computes it.
fn float_floordiv(a: f64, b: f64) -> f64 {
    let m = a % b;
    let mut div = (a - m) / b;
    if m != 0.0 && ((b < 0.0) != (m < 0.0)) {
        div -= 1.0;
    }
    if div != 0.0 {
        let f = div.floor();
        if div - f > 0.5 { f + 1.0 } else { f }
    } else {
        (0.0f64).copysign(a / b)
    }
}

/// `a % b` for floats with the sign of `b`, as in Python.
fn float_mod(a: f64, b: f64) -> f64 {
    let m = a % b;
    if m != 0.0 { if (b < 0.0) != (m < 0.0) { m + b } else { m } } else { (0.0f64).copysign(b) }
}

/// Round `x` to `d` decimal places, ties to even, correctly rounded.
fn round_float(x: f64, d: i64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    if d == 0 {
        return x.round_ties_even();
    }
    if d > 0 {
        if d > 340 {
            return x;
        }
        return format!("{:.*}", d as usize, x).parse().unwrap();
    }
    // to tens, hundreds...: on the exact decimal digits of x
    let k = (-d) as usize;
    let a = x.abs();
    let t = a.trunc();
    let frac = a - t;
    let ts = format!("{t:.0}"); // exact: t is an integer
    let ts = if ts.len() < k + 1 { format!("{}{ts}", "0".repeat(k + 1 - ts.len())) } else { ts };
    let (head, tail) = ts.split_at(ts.len() - k);
    let half = format!("5{}", "0".repeat(k - 1));
    let odd = head.as_bytes().last().is_some_and(|c| (c - b'0') % 2 == 1);
    let up = match tail.cmp(half.as_str()) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Equal => frac > 0.0 || odd,
        std::cmp::Ordering::Less => false,
    };
    let mut h = head.as_bytes().to_vec();
    if up {
        let mut i = h.len();
        loop {
            if i == 0 {
                h.insert(0, b'1');
                break;
            }
            i -= 1;
            if h[i] == b'9' {
                h[i] = b'0';
            } else {
                h[i] += 1;
                break;
            }
        }
    }
    let r: f64 = format!("{}{}", String::from_utf8(h).unwrap(), "0".repeat(k)).parse().unwrap();
    r.copysign(x)
}

fn round_int(x: i64, d: i64) -> Result<i64> {
    if d >= 0 {
        return Ok(x);
    }
    if d < -18 {
        return Ok(0);
    }
    let p = 10i128.pow((-d) as u32);
    let x = x as i128;
    let q = x.div_euclid(p);
    let r = x.rem_euclid(p);
    let q = if 2 * r > p || (2 * r == p && q % 2 != 0) { q + 1 } else { q };
    i64::try_from(q * p).map_err(|_| overflow())
}

/// Exact comparison of an integer with a float: the ordering of `i` against `f`.
/// 2^63, the first float above the int64 range.
const TWO63: f64 = 9_223_372_036_854_775_808.0;

fn cmp_int_float(i: i64, f: f64) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::*;
    if f.is_nan() {
        return None;
    }
    if f >= TWO63 {
        return Some(Less);
    }
    if f < -TWO63 {
        return Some(Greater);
    }
    let t = f.trunc();
    let ti = t as i64; // exact: |t| < 2^63
    Some(match i.cmp(&ti) {
        Equal => {
            let frac = f - t;
            if frac > 0.0 {
                Less
            } else if frac < 0.0 {
                Greater
            } else {
                Equal
            }
        }
        o => o,
    })
}

fn days_of(arr: &Arr, i: usize) -> i64 {
    match arr {
        Arr::Date(v) => v[i] as i64,
        Arr::Ts(v, u) => v[i].div_euclid(86_400 * u.per_second()),
        _ => 0,
    }
}

/// Days as date32, checking the range.
fn date32(d: i64) -> Result<i32> {
    i32::try_from(d).map_err(|_| err("a date is out of the date32 range"))
}

/// The values of `col` converted for `cast` to `dtype` (as bool, int64 or float64 values
/// that `dtype` can hold): floats truncate toward zero; out-of-range values are an error,
/// or clamp with `saturate`.
pub fn cast_col(col: &Col, dtype: DType, saturate: bool) -> Result<Col> {
    let valid = col.validity();
    let (lo, hi): (f64, f64) = match dtype {
        DType::Int8 => (i8::MIN as f64, i8::MAX as f64),
        DType::Int16 => (i16::MIN as f64, i16::MAX as f64),
        DType::Int32 => (i32::MIN as f64, i32::MAX as f64),
        DType::Int64 => (i64::MIN as f64, i64::MAX as f64),
        DType::UInt8 => (0.0, u8::MAX as f64),
        DType::UInt16 => (0.0, u16::MAX as f64),
        DType::UInt32 => (0.0, u32::MAX as f64),
        DType::UInt64 => (0.0, i64::MAX as f64),
        _ => (0.0, 0.0),
    };
    let range_err = |x: String| err(format!("value {x} is out of the range of {}", dtype.name()));
    let arr = match (&col.arr, dtype) {
        (Arr::Null(n), _) => Arr::Null(*n),
        (a, DType::Bool) => Arr::Bool(match a {
            Arr::Bool(v) => v.clone(),
            Arr::Int(v) => v.iter().map(|&x| x != 0).collect(),
            Arr::Float(v) => v.iter().map(|&x| x != 0.0).collect(),
            _ => return Err(err(format!("can't cast a {} value to bool", a.ty().name()))),
        }),
        (a, DType::Float32 | DType::Float64) => {
            let f: Vec<f64> = match a {
                Arr::Bool(v) => v.iter().map(|&b| b as u8 as f64).collect(),
                Arr::Int(v) if dtype == DType::Float32 => v.iter().map(|&x| x as f32 as f64).collect(),
                Arr::Int(v) => v.iter().map(|&x| x as f64).collect(),
                Arr::Float(v) => v.clone(),
                _ => return Err(err(format!("can't cast a {} value to {}", a.ty().name(), dtype.name()))),
            };
            if dtype == DType::Float32 {
                let mut out = Vec::with_capacity(f.len());
                for (&x, &ok) in f.iter().zip(&valid) {
                    let y = x as f32;
                    if ok && y.is_infinite() && x.is_finite() {
                        if !saturate {
                            return Err(range_err(format!("{x}")));
                        }
                        out.push(if x > 0.0 { f32::MAX as f64 } else { f32::MIN as f64 });
                    } else {
                        out.push(y as f64);
                    }
                }
                Arr::Float(out)
            } else {
                Arr::Float(f)
            }
        }
        (a, _) => {
            let mut out = Vec::with_capacity(a.len());
            match a {
                Arr::Bool(v) => out.extend(v.iter().map(|&b| b as i64)),
                Arr::Int(v) => {
                    let (lo, hi) = int_range(dtype);
                    for (&x, &ok) in v.iter().zip(&valid) {
                        if ok && (x < lo || x > hi) {
                            if !saturate {
                                return Err(range_err(format!("{x}")));
                            }
                            out.push(x.clamp(lo, hi));
                        } else {
                            out.push(x);
                        }
                    }
                }
                Arr::Float(v) => {
                    for (&x, &ok) in v.iter().zip(&valid) {
                        if !ok {
                            out.push(0);
                            continue;
                        }
                        let t = x.trunc();
                        // hi of int64 and uint64 is 2^63 - 1, which rounds up to 2^63 as a float
                        let above = if hi >= 9.2e18 { t >= TWO63 } else { t > hi };
                        if t < lo || above || t.is_nan() {
                            if !saturate {
                                return Err(range_err(format!("{x}")));
                            }
                            let (l, h) = int_range(dtype);
                            out.push(if t < lo { l } else { h });
                        } else {
                            out.push(t as i64);
                        }
                    }
                }
                _ => return Err(err(format!("can't cast a {} value to {}", a.ty().name(), dtype.name()))),
            }
            Arr::Int(out)
        }
    };
    Ok(Col::new(arr, col.valid.clone()))
}

fn int_range(dtype: DType) -> (i64, i64) {
    match dtype {
        DType::Int8 => (i8::MIN as i64, i8::MAX as i64),
        DType::Int16 => (i16::MIN as i64, i16::MAX as i64),
        DType::Int32 => (i32::MIN as i64, i32::MAX as i64),
        DType::UInt8 => (0, u8::MAX as i64),
        DType::UInt16 => (0, u16::MAX as i64),
        DType::UInt32 => (0, u32::MAX as i64),
        DType::UInt64 => (0, i64::MAX),
        _ => (i64::MIN, i64::MAX),
    }
}

/// Convert `col` to type `to` (a promotion the binder allowed).
fn promote(col: Col, to: Ty) -> Result<Col> {
    let n = col.len();
    let arr = match (col.arr, to) {
        (Arr::Null(_), t) => {
            let arr = match t {
                Ty::Bool => Arr::Bool(vec![false; n]),
                Ty::Int => Arr::Int(vec![0; n]),
                Ty::Float => Arr::Float(vec![0.0; n]),
                Ty::Str => Arr::Str(vec![Arc::from(""); n]),
                Ty::Date => Arr::Date(vec![0; n]),
                Ty::Ts(u) => Arr::Ts(vec![0; n], u),
                Ty::Null => Arr::Null(n),
            };
            return Ok(Col { arr, valid: Some(vec![false; n]) });
        }
        (Arr::Bool(v), Ty::Int) => Arr::Int(v.iter().map(|&b| b as i64).collect()),
        (Arr::Bool(v), Ty::Float) => Arr::Float(v.iter().map(|&b| b as u8 as f64).collect()),
        (Arr::Int(v), Ty::Float) => Arr::Float(v.iter().map(|&x| x as f64).collect()),
        (Arr::Date(v), Ty::Ts(u)) => {
            let per_day = 86_400 * u.per_second();
            Arr::Ts(v.iter().map(|&d| (d as i64).checked_mul(per_day).ok_or_else(overflow)).collect::<Result<_>>()?, u)
        }
        (Arr::Ts(v, from), Ty::Ts(u)) => {
            if u.per_second() >= from.per_second() {
                let k = u.per_second() / from.per_second();
                Arr::Ts(v.iter().map(|&x| x.checked_mul(k).ok_or_else(overflow)).collect::<Result<_>>()?, u)
            } else {
                Arr::Ts(v, from) // unify always picks the finer unit
            }
        }
        (a, t) if a.ty() == t => a,
        (a, t) => return Err(err(format!("can't convert {} to {}", a.ty().name(), t.name()))),
    };
    Ok(Col { arr, valid: col.valid })
}

impl<'a> Ev<'a> {
    fn eval(&self, t: &Typed) -> Result<V> {
        let nd = self.ndim;
        Ok(match &t.node {
            Node::Leaf(i) => self.leaves[*i].clone(),
            Node::Let(i) => self.lets[*i].clone(),
            Node::Lit(c) => V::scalar(c.clone(), nd),
            Node::Promote(x) => {
                let v = self.eval(x)?;
                V { col: promote(v.col, t.ty)?, shape: v.shape }
            }
            Node::Neg(x) => {
                let v = self.eval(x)?;
                let valid = v.col.validity();
                let arr = match v.col.arr {
                    Arr::Int(a) => Arr::Int(
                        a.iter()
                            .zip(&valid)
                            .map(|(&x, &ok)| if ok { x.checked_neg().ok_or_else(overflow) } else { Ok(0) })
                            .collect::<Result<_>>()?,
                    ),
                    Arr::Float(a) => Arr::Float(a.iter().map(|x| -x).collect()),
                    _ => unreachable!(),
                };
                V { col: Col::new(arr, v.col.valid), shape: v.shape }
            }
            Node::Not(x) => {
                let v = self.eval(x)?;
                let Arr::Bool(a) = v.col.arr else { unreachable!() };
                V { col: Col::new(Arr::Bool(a.iter().map(|b| !b).collect()), v.col.valid), shape: v.shape }
            }
            Node::In(x, set, neg) => {
                let v = self.eval_cow(x)?;
                let r: Vec<bool> = match (&v.col.arr, &set.arr) {
                    // without an early exit, so the loops vectorize
                    (Arr::Int(a), Arr::Int(s)) => a.iter().map(|x| s.iter().fold(false, |r, y| r | (x == y)) != *neg).collect(),
                    (Arr::Float(a), Arr::Float(s)) => a.iter().map(|x| s.iter().fold(false, |r, y| r | (x == y)) != *neg).collect(),
                    _ => unreachable!(),
                };
                V { col: Col::new(Arr::Bool(r), v.col.valid.clone()), shape: v.shape.clone() }
            }
            Node::IsNull(x, neg) => {
                let v = self.eval(x)?;
                let ok = v.col.validity();
                V { col: Col::new(Arr::Bool(ok.iter().map(|&o| o == *neg).collect()), None), shape: v.shape }
            }
            Node::Arith(op, a, b) => {
                let (a, b, shape) = self.pair_scalar(a, b)?;
                let n: usize = shape.iter().product();
                let mut valid = valid_n(&a, &b, n).unwrap_or_else(|| vec![true; n]);
                let col = match (&a.arr, &b.arr) {
                    (Arr::Int(x), Arr::Int(y)) => {
                        let (sx, sy) = (x.len() == 1, y.len() == 1);
                        let mut out = Vec::with_capacity(n);
                        for i in 0..n {
                            if !valid[i] {
                                out.push(0);
                                continue;
                            }
                            let (p, q) = (x[if sx { 0 } else { i }], y[if sy { 0 } else { i }]);
                            let r = match op {
                                BinOp::Add => p.checked_add(q).ok_or_else(overflow)?,
                                BinOp::Sub => p.checked_sub(q).ok_or_else(overflow)?,
                                BinOp::Mul => p.checked_mul(q).ok_or_else(overflow)?,
                                BinOp::FloorDiv | BinOp::Mod if q == 0 => {
                                    valid[i] = false;
                                    0
                                }
                                BinOp::FloorDiv => {
                                    let d = p.checked_div(q).ok_or_else(overflow)?;
                                    if p % q != 0 && ((p < 0) != (q < 0)) { d - 1 } else { d }
                                }
                                BinOp::Mod => {
                                    let r = if q == -1 { 0 } else { p % q };
                                    if r != 0 && ((r < 0) != (q < 0)) { r + q } else { r }
                                }
                                _ => unreachable!(),
                            };
                            out.push(r);
                        }
                        Col::new(Arr::Int(out), Some(valid))
                    }
                    (Arr::Float(x), Arr::Float(y)) => {
                        let v = match op {
                            BinOp::Add => zip2(x, y, |&p, &q| p + q),
                            BinOp::Sub => zip2(x, y, |&p, &q| p - q),
                            BinOp::Mul => zip2(x, y, |&p, &q| p * q),
                            BinOp::Div => zip2(x, y, |&p, &q| p / q),
                            BinOp::FloorDiv => zip2(x, y, |&p, &q| float_floordiv(p, q)),
                            BinOp::Mod => zip2(x, y, |&p, &q| float_mod(p, q)),
                            _ => unreachable!(),
                        };
                        float_col(v, Some(valid))
                    }
                    (Arr::Date(x), Arr::Date(y)) => Col::new(Arr::Int(zip2(x, y, |&p, &q| p as i64 - q as i64)), Some(valid)),
                    _ => unreachable!(),
                };
                V { col, shape }
            }
            Node::Cmp(op, a, b) => {
                let (a, b, shape) = self.pair_scalar(a, b)?;
                let n: usize = shape.iter().product();
                let valid = valid_n(&a, &b, n);
                use std::cmp::Ordering;
                /// Compare by an ordering (None, for NaN, is false for every operator).
                fn ords<A, B>(op: BinOp, x: &[A], y: &[B], f: impl Fn(&A, &B) -> Option<Ordering>) -> Vec<bool> {
                    let t = |o: Option<Ordering>| {
                        o.is_some_and(|o| match op {
                            BinOp::Eq => o.is_eq(),
                            BinOp::Ne => o.is_ne(),
                            BinOp::Lt => o.is_lt(),
                            BinOp::Le => o.is_le(),
                            BinOp::Gt => o.is_gt(),
                            _ => o.is_ge(),
                        })
                    };
                    zip2(x, y, |p, q| t(f(p, q)))
                }
                /// Compare with the operators directly, for types where they agree with `ords`.
                fn direct<T: PartialOrd>(op: BinOp, x: &[T], y: &[T]) -> Vec<bool> {
                    match op {
                        BinOp::Eq => zip2(x, y, |p, q| p == q),
                        BinOp::Ne => zip2(x, y, |p, q| p.partial_cmp(q).is_some_and(Ordering::is_ne)), // false for NaN, as in `ords`
                        BinOp::Lt => zip2(x, y, |p, q| p < q),
                        BinOp::Le => zip2(x, y, |p, q| p <= q),
                        BinOp::Gt => zip2(x, y, |p, q| p > q),
                        _ => zip2(x, y, |p, q| p >= q),
                    }
                }
                let r = match (&a.arr, &b.arr) {
                    (Arr::Bool(x), Arr::Bool(y)) => direct(*op, x, y),
                    (Arr::Int(x), Arr::Int(y)) => direct(*op, x, y),
                    (Arr::Float(x), Arr::Float(y)) => direct(*op, x, y),
                    // an int literal that is exactly a float compares as that float
                    (Arr::Int(x), Arr::Float(y)) if x.len() == 1 && x[0].unsigned_abs() <= 1 << 53 => direct(*op, &[x[0] as f64], y),
                    (Arr::Float(x), Arr::Int(y)) if y.len() == 1 && y[0].unsigned_abs() <= 1 << 53 => direct(*op, x, &[y[0] as f64]),
                    (Arr::Int(x), Arr::Float(y)) => ords(*op, x, y, |&p, &q| cmp_int_float(p, q)),
                    (Arr::Float(x), Arr::Int(y)) => ords(*op, x, y, |&p, &q| cmp_int_float(q, p).map(Ordering::reverse)),
                    (Arr::Str(x), Arr::Str(y)) => ords(*op, x, y, |p, q| Some(p.as_bytes().cmp(q.as_bytes()))),
                    (Arr::Date(x), Arr::Date(y)) => direct(*op, x, y),
                    (Arr::Ts(x, _), Arr::Ts(y, _)) => direct(*op, x, y),
                    _ => unreachable!("compare {:?} {:?}", a.arr.ty(), b.arr.ty()),
                };
                V { col: Col::new(Arr::Bool(r), valid), shape }
            }
            Node::And(a, b) | Node::Or(a, b) => {
                let and = matches!(t.node, Node::And(..));
                let (a, b, shape) = self.pair(a, b)?;
                let (Arr::Bool(x), Arr::Bool(y)) = (&a.arr, &b.arr) else { unreachable!() };
                if a.valid.is_none() && b.valid.is_none() {
                    let v = if and { zip2(x, y, |&p, &q| p && q) } else { zip2(x, y, |&p, &q| p || q) };
                    return Ok(V { col: Col::new(Arr::Bool(v), None), shape });
                }
                let (va, vb) = (a.validity(), b.validity());
                let mut val = Vec::with_capacity(x.len());
                let mut ok = Vec::with_capacity(x.len());
                for i in 0..x.len() {
                    // the deciding value: false for and, true for or
                    let decide = !and;
                    let (p, q) = (va[i].then_some(x[i]), vb[i].then_some(y[i]));
                    let r = if p == Some(decide) || q == Some(decide) {
                        Some(decide)
                    } else if p.is_none() || q.is_none() {
                        None
                    } else {
                        Some(!decide)
                    };
                    val.push(r.unwrap_or(false));
                    ok.push(r.is_some());
                }
                V { col: Col::new(Arr::Bool(val), Some(ok)), shape }
            }
            Node::Cast(x, dtype) => {
                let v = self.eval(x)?;
                V { col: cast_col(&v.col, *dtype, false)?, shape: v.shape }
            }
            Node::Func(f, args, k) => self.func(*f, args, k, t.ty)?,
            Node::Case(arms, other) => {
                let mut vs = Vec::new();
                for (c, v) in arms {
                    vs.push(self.eval_cow(c)?);
                    vs.push(self.eval_cow(v)?);
                }
                if let Some(o) = other {
                    vs.push(self.eval_cow(o)?);
                }
                // the conditions at full length, the values kept as one element if they are
                let shape = vs.iter().fold(vec![1; vs[0].shape.len()], |s: Vec<usize>, v| union_shape(&s, &v.shape));
                let n: usize = shape.iter().product();
                let cols: Vec<Cow<Col>> =
                    vs.into_iter().enumerate().map(|(k, v)| fit(v, &shape, k % 2 == 1 || k == 2 * arms.len())).collect();
                if let Some(col) = case_select(&cols, arms.len(), other.is_some(), t.ty, n) {
                    return Ok(V { col, shape });
                }
                let cols: Vec<Col> = cols.into_iter().map(|c| if c.len() == n { c.into_owned() } else { c.repeat(n) }).collect();
                let m = arms.len();
                let mut pick: Vec<Option<(usize, usize)>> = vec![None; n];
                for (i, p) in pick.iter_mut().enumerate() {
                    for a in 0..m {
                        let c = &cols[2 * a];
                        if c.is_valid(i) && matches!(&c.arr, Arr::Bool(v) if v[i]) {
                            *p = Some((2 * a + 1, i));
                            break;
                        }
                    }
                    if p.is_none() && other.is_some() {
                        *p = Some((2 * m, i));
                    }
                }
                V { col: gather_picks(&cols, &pick, t.ty), shape }
            }
            Node::Coalesce(xs) => {
                let vs = xs.iter().map(|x| self.eval(x)).collect::<Result<Vec<_>>>()?;
                let (cols, shape) = broadcast_all(vs);
                let n: usize = shape.iter().product();
                let pick: Vec<_> = (0..n).map(|i| cols.iter().position(|c| c.is_valid(i)).map(|j| (j, i))).collect();
                V { col: gather_picks(&cols, &pick, t.ty), shape }
            }
            Node::Where(c, x, y) => {
                let mut vs = vec![self.eval_cow(c)?, self.eval_cow(x)?];
                if let Some(y) = y {
                    vs.push(self.eval_cow(y)?);
                }
                // the condition at full length, the branches kept as one element if they are
                let shape = vs.iter().fold(vec![1; vs[0].shape.len()], |s: Vec<usize>, v| union_shape(&s, &v.shape));
                let n: usize = shape.iter().product();
                let cols: Vec<Cow<Col>> = vs.into_iter().enumerate().map(|(k, v)| fit(v, &shape, k > 0)).collect();
                if let Some(col) = select(&cols, t.ty) {
                    return Ok(V { col, shape });
                }
                let cols: Vec<Col> = cols.into_iter().map(|c| if c.len() == n { c.into_owned() } else { c.repeat(n) }).collect();
                let Arr::Bool(cv) = &cols[0].arr else { unreachable!() };
                let pick: Vec<_> = (0..n)
                    .map(|i| {
                        if cols[0].is_valid(i) && cv[i] {
                            Some((1, i))
                        } else if cols.len() == 3 {
                            Some((2, i))
                        } else {
                            None
                        }
                    })
                    .collect();
                V { col: gather_picks(&cols, &pick, t.ty), shape }
            }
        })
    }

    /// Two operands broadcast to one shape.
    /// Like `pair`, but a one-element side stays one element (see `zip2` and `valid_n`).
    /// `t`'s value, borrowed when it is an input or a `let` (they are read, not copied).
    fn eval_cow(&self, t: &Typed) -> Result<Cow<'a, V>> {
        Ok(match &t.node {
            Node::Leaf(i) => Cow::Borrowed(&self.leaves[*i]),
            Node::Let(i) => Cow::Borrowed(&self.lets[*i]),
            _ => Cow::Owned(self.eval(t)?),
        })
    }

    /// Like `pair`, but a one-element side stays one element (see `zip2` and `valid_n`), and
    /// inputs are borrowed.
    fn pair_scalar(&self, a: &Typed, b: &Typed) -> Result<(Cow<'a, Col>, Cow<'a, Col>, Vec<usize>)> {
        let (a, b) = (self.eval_cow(a)?, self.eval_cow(b)?);
        let shape = union_shape(&a.shape, &b.shape);
        Ok((fit(a, &shape, true), fit(b, &shape, true), shape))
    }

    fn pair(&self, a: &Typed, b: &Typed) -> Result<(Col, Col, Vec<usize>)> {
        let (a, b) = (self.eval(a)?, self.eval(b)?);
        let shape = union_shape(&a.shape, &b.shape);
        Ok((a.broadcast(&shape), b.broadcast(&shape), shape))
    }

    fn func(&self, f: Func, args: &[Typed], k: &[i64], ty: Ty) -> Result<V> {
        if matches!(f, Func::Min | Func::Max) {
            let vs = args.iter().map(|a| self.eval(a)).collect::<Result<Vec<_>>>()?;
            let (cols, shape) = broadcast_all(vs);
            let mut valid = cols[0].validity();
            for c in &cols[1..] {
                for (o, v) in valid.iter_mut().zip(c.validity()) {
                    *o &= v;
                }
            }
            let min = f == Func::Min;
            let arr = match ty {
                Ty::Int => {
                    let vs: Vec<&Vec<i64>> = cols.iter().map(|c| if let Arr::Int(v) = &c.arr { v } else { unreachable!() }).collect();
                    Arr::Int(
                        (0..valid.len())
                            .map(|i| vs.iter().map(|v| v[i]).reduce(|a, b| if min { a.min(b) } else { a.max(b) }).unwrap())
                            .collect(),
                    )
                }
                _ => {
                    let vs: Vec<&Vec<f64>> = cols.iter().map(|c| if let Arr::Float(v) = &c.arr { v } else { unreachable!() }).collect();
                    Arr::Float(
                        (0..valid.len())
                            .map(|i| vs.iter().map(|v| v[i]).reduce(|a, b| if min { a.min(b) } else { a.max(b) }).unwrap())
                            .collect(),
                    )
                }
            };
            return Ok(V { col: Col::new(arr, Some(valid)), shape });
        }
        if f == Func::Pow {
            let (a, b, shape) = self.pair(&args[0], &args[1])?;
            let valid = and_valid(&a.valid, &b.valid);
            let (Arr::Float(x), Arr::Float(y)) = (&a.arr, &b.arr) else { unreachable!() };
            return Ok(V { col: float_col(x.iter().zip(y).map(|(&p, &q)| p.powf(q)).collect(), valid), shape });
        }
        let v = self.eval(&args[0])?;
        let shape = v.shape;
        let valid = v.col.validity();
        let col = match (&v.col.arr, f) {
            (Arr::Int(a), _) => match f {
                Func::Abs => Col::new(
                    Arr::Int(
                        a.iter()
                            .zip(&valid)
                            .map(|(&x, &ok)| if ok { x.checked_abs().ok_or_else(overflow) } else { Ok(0) })
                            .collect::<Result<_>>()?,
                    ),
                    Some(valid),
                ),
                Func::Floor | Func::Ceil => v.col.clone(),
                Func::Round => Col::new(
                    Arr::Int(a.iter().zip(&valid).map(|(&x, &ok)| if ok { round_int(x, k[0]) } else { Ok(0) }).collect::<Result<_>>()?),
                    Some(valid),
                ),
                _ => unreachable!(),
            },
            (Arr::Float(a), _) => {
                let g: Box<dyn Fn(f64) -> f64> = match f {
                    Func::Abs => Box::new(f64::abs),
                    Func::Floor => Box::new(f64::floor),
                    Func::Ceil => Box::new(f64::ceil),
                    Func::Sqrt => Box::new(f64::sqrt),
                    Func::Exp => Box::new(f64::exp),
                    Func::Ln => Box::new(f64::ln),
                    Func::Log10 => Box::new(f64::log10),
                    Func::Round => {
                        let d = k[0];
                        Box::new(move |x| round_float(x, d))
                    }
                    _ => unreachable!(),
                };
                float_col(a.iter().map(|&x| g(x)).collect(), Some(valid))
            }
            (arr @ (Arr::Date(_) | Arr::Ts(..)), _) => {
                let n = arr.len();
                let mut ints = Vec::with_capacity(n);
                for (i, &ok) in valid.iter().enumerate().take(n) {
                    if !ok {
                        ints.push(0);
                        continue;
                    }
                    let d = days_of(arr, i);
                    let (y, m, dd) = civil_from_days(d);
                    ints.push(match f {
                        Func::Year => y,
                        Func::Month => m as i64,
                        Func::Day => dd as i64,
                        Func::Doy => d - days_from_civil(y, 1, 1) + 1,
                        Func::MonthStart => days_from_civil(y, m, 1),
                        Func::YearStart => days_from_civil(y, 1, 1),
                        Func::Truncate => match k[0] {
                            0 => d - (d + 3).rem_euclid(7),
                            1 => days_from_civil(y, m, 1),
                            3 => days_from_civil(y, (m - 1) / 3 * 3 + 1, 1),
                            _ => days_from_civil(y, 1, 1),
                        },
                        Func::WaterYear => {
                            if k[0] > 1 && m as i64 >= k[0] {
                                y + 1
                            } else {
                                y
                            }
                        }
                        _ => unreachable!(),
                    });
                }
                let arr = if ty == Ty::Date { Arr::Date(ints.into_iter().map(date32).collect::<Result<_>>()?) } else { Arr::Int(ints) };
                Col::new(arr, Some(valid))
            }
            (Arr::Null(n), _) => Col::new(Arr::Null(*n), None),
            _ => unreachable!(),
        };
        Ok(V { col, shape })
    }
}

/// Values broadcast to their common shape.
fn broadcast_all(vs: Vec<V>) -> (Vec<Col>, Vec<usize>) {
    let shape = vs.iter().fold(vec![1; vs[0].shape.len()], |s: Vec<usize>, v| union_shape(&s, &v.shape));
    (vs.into_iter().map(|v| v.broadcast(&shape)).collect(), shape)
}

/// `where(c, x[, y])` over broadcast columns of one numeric or bool type, element by element;
/// None for other types (strings, dates, a null branch), which `gather_picks` handles.
fn select(cols: &[Cow<Col>], ty: Ty) -> Option<Col> {
    let Arr::Bool(c) = &cols[0].arr else { return None };
    let n = c.len();
    // the condition with its missing elements false, so the loops below test one slice
    let cond: Cow<[bool]> = match &cols[0].valid {
        None => Cow::Borrowed(c),
        Some(v) => Cow::Owned(c.iter().zip(v).map(|(&c, &v)| c && v).collect()),
    };
    // a branch may be one element, used for every element
    fn at<T: Copy>(v: &[T], i: usize) -> T {
        v[if v.len() == 1 { 0 } else { i }]
    }
    let y = cols.get(2);
    let ok = |c: &Col, i: usize| !matches!(c.arr, Arr::Null(_)) && c.valid.as_ref().is_none_or(|v| at(v, i));
    let valid: Option<Vec<bool>> = match (&cols[1].valid, y.map(|y| &y.valid)) {
        (None, Some(None)) => None,
        _ => Some((0..n).map(|i| if cond[i] { ok(&cols[1], i) } else { y.is_some_and(|y| ok(y, i)) }).collect()),
    };
    /// Pick from `x` or `y`, either of which may be one element; a loop per case keeps them simple.
    fn pick<T: Copy>(c: &[bool], x: &[T], y: &[T]) -> Vec<T> {
        match (x.len() == 1, y.len() == 1) {
            (true, true) => c.iter().map(|&c| if c { x[0] } else { y[0] }).collect(),
            (true, false) => c.iter().zip(y).map(|(&c, &y)| if c { x[0] } else { y }).collect(),
            (false, true) => c.iter().zip(x).map(|(&c, &x)| if c { x } else { y[0] }).collect(),
            (false, false) => c.iter().zip(x).zip(y).map(|((&c, &x), &y)| if c { x } else { y }).collect(),
        }
    }
    macro_rules! sel {
        ($var:ident, $zero:expr) => {{
            let Arr::$var(x) = &cols[1].arr else { return None };
            match y.map(|y| &y.arr) {
                Some(Arr::$var(y)) => Arr::$var(pick(&cond, x, y)),
                None => Arr::$var(pick(&cond, x, &[$zero])),
                _ => return None,
            }
        }};
    }
    let arr = match ty {
        Ty::Bool => sel!(Bool, false),
        Ty::Int => sel!(Int, 0),
        Ty::Float => sel!(Float, 0.0),
        _ => return None,
    };
    Some(Col::new(arr, valid))
}

/// `case` over columns `[cond, value, cond, value, ..., other]` (`m` arms; the values may be
/// one element) of one numeric or bool type, element by element; None for other types,
/// which `gather_picks` handles.
fn case_select(cols: &[Cow<Col>], m: usize, other: bool, ty: Ty, n: usize) -> Option<Col> {
    if !matches!(ty, Ty::Bool | Ty::Int | Ty::Float) {
        return None;
    }
    let vals: Vec<&Col> = (0..m).map(|a| &*cols[2 * a + 1]).chain(other.then(|| &*cols[2 * m])).collect();
    // the conditions with their missing elements false
    let conds: Vec<Cow<[bool]>> = (0..m)
        .map(|a| {
            let c = &cols[2 * a];
            let Arr::Bool(v) = &c.arr else { unreachable!() };
            match &c.valid {
                None => Cow::Borrowed(v.as_slice()),
                Some(ok) => Cow::Owned(v.iter().zip(ok).map(|(&v, &o)| v && o).collect()),
            }
        })
        .collect();
    const NONE: u8 = u8::MAX;
    if vals.len() >= NONE as usize {
        return None;
    }
    // the value each element takes: the first true condition's, so later arms go first
    let mut which = vec![if other { m as u8 } else { NONE }; n];
    for (a, c) in conds.iter().enumerate().rev() {
        for (w, &c) in which.iter_mut().zip(c.iter()) {
            *w = if c { a as u8 } else { *w };
        }
    }
    fn at<T: Copy>(v: &[T], i: usize) -> T {
        v[if v.len() == 1 { 0 } else { i }]
    }
    let ok = |c: &Col, i: usize| !matches!(c.arr, Arr::Null(_)) && c.valid.as_ref().is_none_or(|v| at(v, i));
    let valid = if other && vals.iter().all(|c| c.valid.is_none() && !matches!(c.arr, Arr::Null(_))) {
        None
    } else {
        Some(which.iter().enumerate().map(|(i, &w)| w != NONE && ok(vals[w as usize], i)).collect())
    };
    macro_rules! sel {
        ($var:ident, $zero:expr) => {{
            let xs: Vec<&[_]> = vals
                .iter()
                .map(|c| match &c.arr {
                    Arr::$var(v) => Some(v.as_slice()),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            Arr::$var(which.iter().enumerate().map(|(i, &w)| if w == NONE { $zero } else { at(xs[w as usize], i) }).collect())
        }};
    }
    let arr = match ty {
        Ty::Bool => sel!(Bool, false),
        Ty::Int => sel!(Int, 0),
        _ => sel!(Float, 0.0),
    };
    Some(Col::new(arr, valid))
}

/// For each element, the value at `(column, index)` of `cols`, or missing for None.
fn gather_picks(cols: &[Col], pick: &[Option<(usize, usize)>], ty: Ty) -> Col {
    let n = pick.len();
    let valid: Vec<bool> = pick.iter().map(|p| p.is_some_and(|(c, i)| cols[c].is_valid(i))).collect();
    macro_rules! g {
        ($var:ident, $zero:expr) => {
            Arr::$var(
                pick.iter()
                    .map(|p| match p {
                        Some((c, i)) => match &cols[*c].arr {
                            Arr::$var(v) => v[*i].clone(),
                            _ => $zero,
                        },
                        None => $zero,
                    })
                    .collect(),
            )
        };
    }
    let arr = match ty {
        Ty::Null => Arr::Null(n),
        Ty::Bool => g!(Bool, false),
        Ty::Int => g!(Int, 0),
        Ty::Float => g!(Float, 0.0),
        Ty::Str => g!(Str, Arc::from("")),
        Ty::Date => g!(Date, 0),
        Ty::Ts(u) => Arr::Ts(
            pick.iter()
                .map(|p| match p {
                    Some((c, i)) => match &cols[*c].arr {
                        Arr::Ts(v, _) => v[*i],
                        _ => 0,
                    },
                    None => 0,
                })
                .collect(),
            u,
        ),
    };
    Col::new(arr, Some(valid))
}

/// Gather rows of a one-dimensional value laid out along dim `dim` of `ndim` dims.
pub fn along(col: Col, dim: usize, ndim: usize) -> V {
    let mut shape = vec![1; ndim];
    shape[dim] = col.len();
    V { col, shape }
}

/// Broadcast a value to `shape` and return its column (used for results).
pub fn materialize(v: V, shape: &[usize]) -> Col {
    if v.shape == shape {
        return v.col;
    }
    let idx = broadcast_index(&v.shape, shape);
    v.col.take(&idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scope over named one-dimensional columns.
    struct Cols(Vec<(&'static str, Col)>);

    impl Scope for Cols {
        fn name(&mut self, name: &str) -> Result<Option<Leaf>> {
            Ok(self.0.iter().position(|(n, _)| *n == name).map(|i| Leaf { index: i, ty: self.0[i].1.arr.ty() }))
        }
        fn dotted(&mut self, _: &str, _: &str) -> Result<Option<Leaf>> {
            Ok(None)
        }
        fn param(&self, path: &[String]) -> Result<Lit> {
            match path[0].as_str() {
                "t" => Ok(Lit::Float(0.5)),
                _ => Err(err("unknown parameter")),
            }
        }
    }

    fn run(src: &str, cols: Vec<(&'static str, Col)>) -> Result<Col> {
        let mut s = Cols(cols);
        let p = bind(&[], src, &mut s)?;
        let n = s.0.iter().map(|(_, c)| c.len()).max().unwrap_or(1);
        let leaves: Vec<V> = s.0.iter().map(|(_, c)| V { col: c.clone(), shape: vec![c.len()] }).collect();
        Ok(materialize(eval(&p, &leaves, 1)?, &[n]))
    }

    fn ints(v: &[Option<i64>]) -> Col {
        Col::new(Arr::Int(v.iter().map(|x| x.unwrap_or(0)).collect()), Some(v.iter().map(Option::is_some).collect()))
    }

    fn floats(v: &[f64]) -> Col {
        Col::new(Arr::Float(v.to_vec()), None)
    }

    fn opt_i(c: &Col) -> Vec<Option<i64>> {
        let Arr::Int(v) = &c.arr else { panic!("{:?}", c.arr.ty()) };
        (0..v.len()).map(|i| c.is_valid(i).then_some(v[i])).collect()
    }

    fn opt_f(c: &Col) -> Vec<Option<f64>> {
        let Arr::Float(v) = &c.arr else { panic!("{:?}", c.arr.ty()) };
        (0..v.len()).map(|i| c.is_valid(i).then_some(v[i])).collect()
    }

    fn opt_b(c: &Col) -> Vec<Option<bool>> {
        let Arr::Bool(v) = &c.arr else { panic!("{:?}", c.arr.ty()) };
        (0..v.len()).map(|i| c.is_valid(i).then_some(v[i])).collect()
    }

    #[test]
    fn arithmetic() {
        let x = || ints(&[Some(7), Some(-7), None, Some(0)]);
        assert_eq!(opt_i(&run("x // 2", vec![("x", x())]).unwrap()), [Some(3), Some(-4), None, Some(0)]);
        assert_eq!(opt_i(&run("x % -3", vec![("x", x())]).unwrap()), [Some(-2), Some(-1), None, Some(0)]);
        assert_eq!(opt_i(&run("7 // x", vec![("x", x())]).unwrap()), [Some(1), Some(-1), None, None]);
        assert_eq!(opt_f(&run("x / 2", vec![("x", x())]).unwrap()), [Some(3.5), Some(-3.5), None, Some(0.0)]);
        assert_eq!(opt_f(&run("x / 0", vec![("x", x())]).unwrap()), [Some(f64::INFINITY), Some(f64::NEG_INFINITY), None, None]);
        assert_eq!(opt_f(&run("-7.5 // 2 + 0 * x", vec![("x", x())]).unwrap())[0], Some(-4.0));
        assert_eq!(opt_f(&run("-7.5 % 2 + 0 * x", vec![("x", x())]).unwrap())[0], Some(0.5));
        let e = run("x * 9223372036854775807", vec![("x", x())]).unwrap_err().to_string();
        assert!(e.contains("overflow"), "{e}");
        // the fill under a missing value doesn't overflow
        let big = Col::new(Arr::Int(vec![i64::MIN, 1]), Some(vec![false, true]));
        assert_eq!(opt_i(&run("x - 1", vec![("x", big)]).unwrap()), [None, Some(0)]);
        assert_eq!(opt_f(&run("sqrt(x)", vec![("x", floats(&[4.0, -1.0]))]).unwrap()), [Some(2.0), None]);
        assert_eq!(opt_f(&run("x * $t", vec![("x", floats(&[4.0, -1.0]))]).unwrap()), [Some(2.0), Some(-0.5)]);
    }

    #[test]
    fn one_element_operands() {
        // a one-element column broadcasts without being expanded first
        let x = || ints(&[Some(1), None, Some(3)]);
        let s = |v: Option<i64>| ints(&[v]);
        assert_eq!(opt_i(&run("x + s", vec![("x", x()), ("s", s(Some(2)))]).unwrap()), [Some(3), None, Some(5)]);
        assert_eq!(opt_i(&run("s - x", vec![("x", x()), ("s", s(Some(2)))]).unwrap()), [Some(1), None, Some(-1)]);
        assert_eq!(opt_i(&run("x + s", vec![("x", x()), ("s", s(None))]).unwrap()), [None, None, None]);
        assert_eq!(opt_b(&run("x < s", vec![("x", x()), ("s", s(Some(2)))]).unwrap()), [Some(true), None, Some(false)]);
        assert_eq!(opt_b(&run("s >= x", vec![("x", x()), ("s", s(None))]).unwrap()), [None, None, None]);
        assert_eq!(opt_i(&run("where(x > 1, s, 0)", vec![("x", x()), ("s", s(Some(9)))]).unwrap()), [Some(0), Some(0), Some(9)]);
        assert_eq!(opt_i(&run("where(x > 1, s, 0)", vec![("x", x()), ("s", s(None))]).unwrap()), [Some(0), Some(0), None]);
        assert_eq!(opt_i(&run("where(x > 1, 5)", vec![("x", x())]).unwrap()), [None, None, Some(5)]);
        // NaN compares false under every operator, != included
        let f = || floats(&[f64::NAN, 1.0]);
        assert_eq!(opt_b(&run("x != 1.0", vec![("x", f())]).unwrap())[1], Some(false));
        let ne = run("x != x", vec![("x", f())]).unwrap();
        assert_eq!(opt_b(&ne)[1], Some(false));
        assert!(matches!(&ne.arr, Arr::Bool(v) if !v[0]));
    }

    #[test]
    fn logic() {
        let b = Col::new(Arr::Bool(vec![true, false, false, true]), Some(vec![true, true, false, false]));
        let t = Col::new(Arr::Bool(vec![true, true, true, true]), None);
        assert_eq!(opt_b(&run("b and t", vec![("b", b.clone()), ("t", t.clone())]).unwrap()), [Some(true), Some(false), None, None]);
        assert_eq!(opt_b(&run("b or t", vec![("b", b.clone()), ("t", t.clone())]).unwrap()), [Some(true); 4]);
        assert_eq!(opt_b(&run("b and false", vec![("b", b.clone())]).unwrap()), [Some(false); 4]);
        assert_eq!(opt_b(&run("b or null", vec![("b", b.clone())]).unwrap()), [Some(true), None, None, None]);
        assert_eq!(opt_b(&run("b is null", vec![("b", b.clone())]).unwrap()), [Some(false), Some(false), Some(true), Some(true)]);
        let x = ints(&[Some(1), Some(2), Some(3), None]);
        assert_eq!(opt_b(&run("x in (1, 3)", vec![("x", x.clone())]).unwrap()), [Some(true), Some(false), Some(true), None]);
        assert_eq!(opt_b(&run("x not between 2 and 3", vec![("x", x.clone())]).unwrap()), [Some(true), Some(false), Some(false), None]);
        assert_eq!(
            opt_i(&run("case when x > 2 then 1 when x > 1 then 2 end", vec![("x", x.clone())]).unwrap()),
            [None, Some(2), Some(1), None]
        );
        assert_eq!(
            opt_f(&run("case when x > 2 then 1 else 0.5 end", vec![("x", x.clone())]).unwrap()),
            [Some(0.5), Some(0.5), Some(1.0), Some(0.5)]
        );
        assert_eq!(opt_i(&run("coalesce(x, 0)", vec![("x", x.clone())]).unwrap()), [Some(1), Some(2), Some(3), Some(0)]);
        assert_eq!(opt_i(&run("where(x > 1, x)", vec![("x", x.clone())]).unwrap()), [None, Some(2), Some(3), None]);
        assert_eq!(opt_i(&run("where(x > 1, x, -1)", vec![("x", x.clone())]).unwrap()), [Some(-1), Some(2), Some(3), Some(-1)]);
        assert_eq!(opt_i(&run("clamp(x, 2, 2)", vec![("x", x.clone())]).unwrap()), [Some(2), Some(2), Some(2), None]);
        // in-lists: a missing value stays missing, as the ored `=`s leave it
        assert_eq!(opt_b(&run("x not in (1, 3)", vec![("x", x.clone())]).unwrap()), [Some(false), Some(true), Some(false), None]);
        assert_eq!(opt_b(&run("x in (2, 2.5)", vec![("x", x.clone())]).unwrap()), [Some(false), Some(true), Some(false), None]);
        let f = Col::new(Arr::Float(vec![f64::NAN, -0.0, 2.5, 1.0]), Some(vec![true, true, true, false]));
        assert_eq!(opt_b(&run("f in (0.0, 2.5)", vec![("f", f.clone())]).unwrap()), [Some(false), Some(true), Some(true), None]);
        assert_eq!(opt_b(&run("f not in (0.0, 2.5)", vec![("f", f.clone())]).unwrap()), [Some(true), Some(false), Some(false), None]);
        // case: a missing condition is not taken, a taken value may be missing, and values
        // may be columns or one element
        let b = Col::new(Arr::Bool(vec![true, false, true, true]), Some(vec![true, true, false, true]));
        assert_eq!(
            opt_i(&run("case when b then x when x > 1 then 7 end", vec![("b", b.clone()), ("x", x.clone())]).unwrap()),
            [Some(1), Some(7), Some(7), None]
        );
        assert_eq!(
            opt_i(&run("case when b then 5 else x end", vec![("b", b.clone()), ("x", x.clone())]).unwrap()),
            [Some(5), Some(2), Some(3), Some(5)]
        );
        assert_eq!(
            opt_b(&run("case when x > 1 then b end", vec![("b", b.clone()), ("x", x.clone())]).unwrap()),
            [None, Some(false), None, None]
        );
        assert_eq!(
            opt_f(&run("case when x > 1 then 1.5 else 0 end", vec![("x", x.clone())]).unwrap()),
            [Some(0.0), Some(1.5), Some(1.5), Some(0.0)]
        );
        assert_eq!(opt_i(&run("case when x > 1 then null else 4 end", vec![("x", x.clone())]).unwrap()), [Some(4), None, None, Some(4)]);
    }

    #[test]
    fn exact_compare() {
        let x = ints(&[Some((1 << 53) + 1), Some(1 << 53)]);
        assert_eq!(opt_b(&run("x > 9007199254740992.0", vec![("x", x)]).unwrap()), [Some(true), Some(false)]);
    }

    #[test]
    fn rounding() {
        assert_eq!(round_float(2.675, 2), 2.67);
        assert_eq!(round_float(0.125, 2), 0.12);
        assert_eq!(round_float(2.5, 0), 2.0);
        assert_eq!(round_float(1250.0, -2), 1200.0);
        assert_eq!(round_float(1350.0, -2), 1400.0);
        assert_eq!(round_float(-1251.0, -2), -1300.0);
        assert_eq!(round_float(40.0, -2), 0.0);
        assert_eq!(round_float(60.0, -2), 100.0);
        assert_eq!(round_int(1250, -2).unwrap(), 1200);
        assert_eq!(round_int(-1350, -2).unwrap(), -1400);
    }

    #[test]
    fn dates() {
        let d = Col::new(Arr::Date(vec![parse_date("2021-10-05").unwrap() as i32, parse_date("2021-02-28").unwrap() as i32]), None);
        assert_eq!(opt_i(&run("water_year(d, 10)", vec![("d", d.clone())]).unwrap()), [Some(2022), Some(2021)]);
        assert_eq!(opt_i(&run("doy(d)", vec![("d", d.clone())]).unwrap()), [Some(278), Some(59)]);
        assert_eq!(opt_b(&run("d >= '2021-03-01'", vec![("d", d.clone())]).unwrap()), [Some(true), Some(false)]);
        let r = run("truncate(d, 'quarter')", vec![("d", d.clone())]).unwrap();
        assert_eq!(r.arr, Arr::Date(vec![parse_date("2021-10-01").unwrap() as i32, parse_date("2021-01-01").unwrap() as i32]));
        let r = run("truncate(d, 'week')", vec![("d", d.clone())]).unwrap(); // a Tuesday and a Sunday
        assert_eq!(r.arr, Arr::Date(vec![parse_date("2021-10-04").unwrap() as i32, parse_date("2021-02-22").unwrap() as i32]));
        assert_eq!(opt_i(&run("d - month_start(d)", vec![("d", d)]).unwrap()), [Some(4), Some(27)]);
    }

    #[test]
    fn casts() {
        let f = Col::new(Arr::Float(vec![1.9, -1.9, 300.0]), None);
        assert!(cast_col(&f, DType::Int8, false).unwrap_err().to_string().contains("out of the range of int8"));
        assert_eq!(cast_col(&f, DType::Int8, true).unwrap().arr, Arr::Int(vec![1, -1, 127]));
        assert_eq!(cast_col(&f, DType::UInt8, true).unwrap().arr, Arr::Int(vec![1, 0, 255]));
        let big = Col::new(Arr::Float(vec![9.3e18]), None);
        assert!(cast_col(&big, DType::Int64, false).is_err());
        assert_eq!(cast_col(&big, DType::Int64, true).unwrap().arr, Arr::Int(vec![i64::MAX]));
        assert_eq!(opt_i(&run("cast(x as int16)", vec![("x", floats(&[2.7]))]).unwrap()), [Some(2)]);
    }

    #[test]
    fn type_errors() {
        let x = || vec![("x", ints(&[Some(1)])), ("s", Col::new(Arr::Str(vec![Arc::from("a")]), None))];
        for (src, msg) in [
            ("x + s", "+ needs a number, not a string value at position 5"),
            ("s > 1", "can't compare string with int64"),
            ("case when x then 1 end", "expected a bool"),
            ("y", "undefined name \"y\""),
            ("foo(x)", "unknown function"),
            ("round(x, 1.5)", "integer number of decimals"),
            ("year(x)", "needs a date"),
            ("where(x > 0, s, 1)", "can't mix string and int64"),
            ("min()", "at least 1"),
        ] {
            let e = run(src, x()).unwrap_err().to_string();
            assert!(e.contains(msg), "{src:?}: {e}");
        }
    }
}
