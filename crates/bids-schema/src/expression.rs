//! BIDS schema expression language evaluator.
//!
//! The BIDS schema embeds a small JavaScript-like expression language in its
//! selectors and checks.  This module parses those expressions via
//! [`oxc_parser`] and walks the resulting AST to produce a [`serde_json::Value`]
//! result (truthy/falsy).
//!
//! Custom BIDS-DSL functions (`length`, `count`, `intersects`, `exists`, …)
//! are implemented as Rust functions dispatched from `eval_function`.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BinaryOperator, Expression, LogicalOperator, ObjectPropertyKind, Statement, UnaryOperator,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

// ============================================================================
// Value Extension Trait
// ============================================================================

/// Extension methods on [`serde_json::Value`] for JavaScript-style semantics.
pub trait ValueExt {
    /// JavaScript-style truthiness.
    fn is_truthy(&self) -> bool;
    /// Attempt to coerce a value to `f64` (numbers pass through, strings are
    /// parsed).
    ///
    /// Deliberately *not* named `as_f64`: `serde_json::Value` has an inherent `as_f64` that
    /// only accepts numbers, and Rust resolves inherent methods before trait methods. A
    /// trait method of that name would be silently shadowed at every call site, so string
    /// columns (TSV values are `Value::String`) would never coerce.
    fn coerce_f64(&self) -> Option<f64>;
    /// Return a JavaScript-compatible type name.
    fn type_name(&self) -> &'static str;
}

impl ValueExt for Value {
    fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(_) => true,
        }
    }

    fn coerce_f64(&self) -> Option<f64> {
        match self {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.parse::<f64>().ok(),
            _ => None,
        }
    }

    fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }
}

// ============================================================================
// Evaluation context
// ============================================================================

/// The environment a schema expression is evaluated against — the set of
/// bindings its bare identifiers resolve to.
///
/// BIDS selectors and checks are written as if their fields were local variables
/// (`suffix == "bold"`, `"RepetitionTime" in sidecar`, `intersects(dataset.modalities, …)`).
/// Pairing such an expression with this environment forms something like a
/// *quosure*, and evaluating it is *data-masking*: an identifier names a slot in
/// the bound data rather than a lexical variable. `eval_ir` performs that
/// masking, resolving each identifier against the bindings below.
///
/// The bindings come from two scopes, held by reference:
/// - `file` — the per-file bindings (`path`, `suffix`, `sidecar`, `associations`, …).
/// - `dataset` / `schema` / `subject` — shared bindings, the same for every file
///   in a dataset.
///
/// This is the Rust counterpart to the reference TS validator, which evaluates
/// `with (context)` against a live context object.
#[derive(Debug, Clone, Copy)]
pub struct EvalContext<'a> {
    /// Per-file bindings (`path`, `entities`, `suffix`, `sidecar`, `associations`, …).
    file: &'a Value,
    /// Bindings shared by every file in the dataset.
    dataset: &'a Value,
    schema: &'a Value,
    subject: &'a Value,
}

impl<'a> EvalContext<'a> {
    /// Bind the per-file value together with the shared dataset-scope values.
    pub fn new(file: &'a Value, dataset: &'a Value, schema: &'a Value, subject: &'a Value) -> Self {
        EvalContext {
            file,
            dataset,
            schema,
            subject,
        }
    }

    /// Bind only a per-file value; the shared `dataset` / `schema` / `subject`
    /// identifiers resolve to `null`. Suitable for selector sets that reference
    /// only file-level fields (e.g. association selectors).
    pub fn file_only(file: &'a Value, null: &'a Value) -> Self {
        EvalContext {
            file,
            dataset: null,
            schema: null,
            subject: null,
        }
    }

    /// Look up a top-level identifier, returning a borrow into whichever scope
    /// holds it: `dataset` / `schema` / `subject` from the shared bindings, and
    /// any other name from the per-file bindings.
    pub fn get(&self, name: &str) -> Option<&'a Value> {
        match name {
            "dataset" => Some(self.dataset),
            "schema" => Some(self.schema),
            "subject" => Some(self.subject),
            _ => self.file.get(name),
        }
    }
}

// ============================================================================
// Public API
// ============================================================================

/// Parse and evaluate a BIDS schema expression, returning its value.
///
/// The expression is parsed and lowered to an owned `Expr` exactly once — the result is
/// cached per source string (see `compile_expression`) — so evaluating the same selector
/// across thousands of files walks the cached tree without re-invoking the oxc parser.
pub fn evaluate(expr_str: &str, context: &EvalContext) -> Result<Value, String> {
    if expr_str.trim().is_empty() {
        return Ok(Value::Null);
    }
    let compiled = compile_expression(expr_str)?;
    eval_ir(&compiled, context).map(|c| c.into_owned())
}

/// Evaluate a BIDS schema expression and return whether the result is truthy.
pub fn evaluate_bool(expr_str: &str, context: &EvalContext) -> Result<bool, String> {
    evaluate(expr_str, context).map(|v| v.is_truthy())
}

/// Determine if a set of selectors matches the current context.
///
/// Selectors are expressions (e.g. `datatype == "anat"`) defined in the schema
/// that must all evaluate to true for a rule to apply.
///
/// A selector that evaluates to `null` does not apply the rule, per the schema. A selector this
/// evaluator *cannot* evaluate is indistinguishable from that here, and so silently disables its
/// rule — which is how unsupported syntax (parenthesized expressions, `**`) once turned off nine
/// rules unnoticed. `every_schema_expression_evaluates` (tests/expression_conformance.rs) asserts
/// that no expression in the bundled schema errors, so this branch is unreachable in practice.
pub fn do_selectors_select(selectors: Option<&[String]>, context: &EvalContext) -> bool {
    let mut applies = true;
    if let Some(selector) = selectors {
        for s in selector {
            match evaluate_bool(s, context) {
                Ok(res) => {
                    if !res {
                        applies = false;
                        break;
                    }
                }
                Err(_) => {
                    applies = false;
                    break;
                }
            }
        }
    }
    applies
}

/// The names an expression looks up in its [`EvalContext`], so a caller can tell what it depends
/// on: `intersects(dataset.datatypes, ["meg"])` reads `dataset`.
///
/// Only the names: not the fields read off them (`datatypes`), nor the functions called
/// (`intersects`).
///
/// # Errors
///
/// If the expression does not parse, or uses syntax [`evaluate`] does not support.
pub fn identifiers(expr_str: &str) -> Result<BTreeSet<String>, String> {
    fn collect(expr: &Expr, names: &mut BTreeSet<String>) {
        match expr {
            Expr::Bool(_) | Expr::Num(_) | Expr::Str(_) | Expr::Null => {}
            Expr::Ident(name) => {
                names.insert(name.clone());
            }
            Expr::StaticMember { object, .. } => collect(object, names),
            Expr::Unary { argument, .. } => collect(argument, names),
            Expr::ComputedMember {
                object: left,
                index: right,
            }
            | Expr::Binary { left, right, .. }
            | Expr::Logical { left, right, .. } => {
                collect(left, names);
                collect(right, names);
            }
            Expr::Call { args: items, .. } | Expr::Array(items) => {
                items.iter().for_each(|item| collect(item, names));
            }
            Expr::Object(fields) => fields.iter().for_each(|(_, value)| collect(value, names)),
        }
    }
    let mut names = BTreeSet::new();
    collect(&*compile_expression(expr_str)?, &mut names);
    Ok(names)
}

// ============================================================================
// Macros — kept internal, used only within this module
// ============================================================================

/// Compute a numeric binary operation with null-propagation.
/// Returns `Value::Null` when either operand is null or non-numeric.
/// The closure receives two `f64`s and returns `Option<f64>` (returning `None`
/// signals an error like division by zero, which maps to `Null`).
macro_rules! numeric_binop {
    ($left:expr_2021, $right:expr_2021, |$a:ident, $b:ident| $calc:expr_2021) => {{
        if $left.is_null() || $right.is_null() {
            Ok(Value::Null)
        } else {
            match ($left.coerce_f64(), $right.coerce_f64()) {
                (Some($a), Some($b)) => match $calc {
                    Some(res) => Ok(to_json_number(res)),
                    None => Ok(Value::Null),
                },
                _ => Ok(Value::Null),
            }
        }
    }};
}

/// Compute an ordering comparison (`<`, `>`, `<=`, `>=`).
///
/// Ordering comparisons neither propagate null nor blanket-return `false`: they coerce null to
/// `0`, exactly as JavaScript's relational operators do (`ToNumber(null) == 0`). So `null > 1`
/// is `false` but `null >= -60` is `true`.
///
/// This is deliberately *not* what bids-specification's `src/schema/README.md` says — its table
/// reads "`null == 1` ⇒ `false` … Also `<`, `>`, `<=` and `>=`", which would make
/// `null >= -60` false. That is wrong: it would fire `SUSPICIOUS_NEGATIVE_EVENT_ONSET` on every
/// events.tsv with no `onset` column, which the reference validator does not do. The schema's
/// own `meta.expression_tests` covers `null == 1` but no ordering case, so nothing catches the
/// discrepancy. See bids-specification#2149, which reports exactly this prose-vs-tests conflict.
///
/// A non-numeric operand (e.g. `"n/a"`) still yields `false`, matching NaN comparison in JS.
macro_rules! cmp_binop {
    ($left:expr_2021, $right:expr_2021, |$a:ident, $b:ident| $calc:expr_2021) => {{
        // `ToNumber(null) == 0`; everything else coerces normally.
        let lv = if $left.is_null() {
            Some(0.0)
        } else {
            $left.coerce_f64()
        };
        let rv = if $right.is_null() {
            Some(0.0)
        } else {
            $right.coerce_f64()
        };
        match (lv, rv) {
            (Some($a), Some($b)) => Ok(Value::Bool($calc)),
            _ => Ok(Value::Bool(false)),
        }
    }};
}

/// Validate argument count (exact).
macro_rules! require_args {
    ($args:expr_2021, $count:expr_2021, $name:expr_2021) => {
        if $args.len() != $count {
            return Err(format!("{}() takes exactly {} arguments", $name, $count));
        }
    };
    ($args:expr_2021, $min:expr_2021, $max:expr_2021, $name:expr_2021) => {
        if $args.len() < $min || $args.len() > $max {
            return Err(format!(
                "{}() takes between {} and {} arguments",
                $name, $min, $max
            ));
        }
    };
}

/// Return `Ok(Value::Null)` early if any argument is null.
macro_rules! propagate_null {
    ($args:expr_2021) => {
        if $args.iter().any(|a| a.is_null()) {
            return Ok(Value::Null);
        }
    };
}

// ============================================================================
// Helpers
// ============================================================================

/// Convert an `f64` to a JSON number, preferring integer representation when
/// the value is whole and within `i64` range.
fn to_json_number(f: f64) -> Value {
    if f == f.floor() && f.abs() < i64::MAX as f64 {
        serde_json::json!(f as i64)
    } else {
        serde_json::json!(f)
    }
}

/// Render a value the way JavaScript's `+` would when concatenating (a bare string, not JSON —
/// so `"a" + "b"` is `ab`, never `"a""b"`).
fn js_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Coerce a [`Value`] to a sort-friendly string (avoids quoting for
/// `Value::String`, falls back to `Display` for other types).
fn value_to_sort_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ============================================================================
// AST Evaluation
// ============================================================================

// ── Owned expression IR ─────────────────────────────────────────────────────
//
// The oxc AST borrows its arena, so it cannot outlive a parse. To evaluate a selector
// across many files without re-parsing, the supported oxc `Expression` subset is lowered
// into this arena-free tree once (cached by `compile_expression`) and walked per file by
// `eval_ir`. Operator enums are reused from oxc (fieldless, `Copy`, `'static`), so their
// semantics stay identical to the parser's.
#[derive(Debug)]
enum Expr {
    Bool(bool),
    Num(f64),
    Str(String),
    Null,
    Ident(String),
    StaticMember {
        object: Box<Expr>,
        property: String,
    },
    ComputedMember {
        object: Box<Expr>,
        index: Box<Expr>,
    },
    Binary {
        op: BinaryOperator,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Logical {
        op: LogicalOperator,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Unary {
        op: UnaryOperator,
        argument: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
}

/// Parse and lower a selector to an owned [`Expr`], caching the result per source string.
///
/// The oxc parse + lowering happens once per unique expression; every later call is a map
/// lookup and an `Arc` clone. Lowering *errors* (parse failures, unsupported syntax) are
/// cached too, so a malformed selector is diagnosed once rather than re-parsed per file. The
/// cache is process-global and read-mostly (a schema's selector set is fixed), so it uses an
/// `RwLock` to keep concurrent evaluation — ingest and validation both run files in parallel
/// — off a single mutex.
fn compile_expression(expr_str: &str) -> Result<Arc<Expr>, String> {
    /// Source string → its compiled IR (or the cached lowering error).
    type ExprCache = RwLock<HashMap<String, Result<Arc<Expr>, String>>>;
    static CACHE: OnceLock<ExprCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    if let Some(hit) = cache.read().unwrap().get(expr_str) {
        return hit.clone();
    }
    let compiled = compile_uncached(expr_str).map(Arc::new);
    cache
        .write()
        .unwrap()
        .insert(expr_str.to_string(), compiled.clone());
    compiled
}

/// Parse one expression string with oxc and lower it to an owned [`Expr`] (no caching).
fn compile_uncached(expr_str: &str) -> Result<Expr, String> {
    // Double backslashes so that JS string-literal unescaping in the parser preserves regex
    // escapes such as `\S` and `\.` (otherwise `'\S'` would decode to the literal `S`). This
    // mirrors the TS validator, which compiles `expr.replace(/\\/g, '\\\\')`.
    let escaped = expr_str.replace('\\', "\\\\");
    let allocator = Allocator::default();
    let parser = Parser::new(&allocator, &escaped, SourceType::default());
    let ret = parser.parse();
    if !ret.diagnostics.is_empty() {
        return Err(format!(
            "Parse error for '{}': {:?}",
            expr_str, ret.diagnostics[0]
        ));
    }

    if ret.program.body.is_empty() {
        if let Some(dir) = ret.program.directives.first() {
            return Ok(Expr::Str(dir.directive.to_string()));
        }
        return Ok(Expr::Null);
    }

    if let Statement::ExpressionStatement(expr_stmt) = &ret.program.body[0] {
        lower(&expr_stmt.expression)
    } else {
        Err("Expected an expression statement".to_string())
    }
}

/// Lower a supported oxc [`Expression`] node to the owned [`Expr`] IR. Structural errors
/// (spread, non-identifier callee, computed object keys, unsupported node kinds) surface
/// here; operand/operator-specific errors stay in [`eval_ir`] — both still reach the caller
/// as an `Err` from [`evaluate`], matching the previous single-pass evaluator.
fn lower(expr: &Expression) -> Result<Expr, String> {
    match expr {
        // OXC keeps parentheses as their own AST node; unwrap to the inner expression.
        Expression::ParenthesizedExpression(paren) => lower(&paren.expression),

        // ── Literals ────────────────────────────────────────────────────
        Expression::BooleanLiteral(lit) => Ok(Expr::Bool(lit.value)),
        Expression::NumericLiteral(lit) => Ok(Expr::Num(lit.value)),
        Expression::StringLiteral(lit) => Ok(Expr::Str(lit.value.to_string())),
        Expression::NullLiteral(_) => Ok(Expr::Null),

        // ── Identifiers & member access ─────────────────────────────────
        Expression::Identifier(id) => Ok(Expr::Ident(id.name.to_string())),
        Expression::StaticMemberExpression(member) => Ok(Expr::StaticMember {
            object: Box::new(lower(&member.object)?),
            property: member.property.name.to_string(),
        }),
        Expression::ComputedMemberExpression(member) => Ok(Expr::ComputedMember {
            object: Box::new(lower(&member.object)?),
            index: Box::new(lower(&member.expression)?),
        }),

        // ── Operators (evaluated in `eval_ir`) ──────────────────────────
        Expression::BinaryExpression(bin) => Ok(Expr::Binary {
            op: bin.operator,
            left: Box::new(lower(&bin.left)?),
            right: Box::new(lower(&bin.right)?),
        }),
        Expression::LogicalExpression(log) => Ok(Expr::Logical {
            op: log.operator,
            left: Box::new(lower(&log.left)?),
            right: Box::new(lower(&log.right)?),
        }),
        Expression::UnaryExpression(unary) => Ok(Expr::Unary {
            op: unary.operator,
            argument: Box::new(lower(&unary.argument)?),
        }),

        // ── Function calls ──────────────────────────────────────────────
        Expression::CallExpression(call) => {
            let name = match &call.callee {
                Expression::Identifier(id) => id.name.to_string(),
                _ => return Err("Expected identifier for function call".to_string()),
            };
            let args = call
                .arguments
                .iter()
                .map(|arg| {
                    arg.as_expression()
                        .ok_or_else(|| "Spread arguments not supported".to_string())
                        .and_then(lower)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Call { name, args })
        }

        // ── Array literals ──────────────────────────────────────────────
        Expression::ArrayExpression(arr) => {
            let elems = arr
                .elements
                .iter()
                .map(|elem| {
                    elem.as_expression()
                        .ok_or_else(|| "Spread elements not supported".to_string())
                        .and_then(lower)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Array(elems))
        }

        Expression::ObjectExpression(obj) => {
            let mut props = Vec::with_capacity(obj.properties.len());
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return Err("Spread properties not supported".to_string());
                };
                let key = p
                    .key
                    .static_name()
                    .ok_or_else(|| "Computed object keys not supported".to_string())?;
                props.push((key.to_string(), lower(&p.value)?));
            }
            Ok(Expr::Object(props))
        }

        other => Err(format!(
            "Unsupported expression type: {}",
            std::any::type_name_of_val(other)
        )),
    }
}

/// Walk the owned [`Expr`] IR, resolving its identifiers against `ctx`
/// (the data-masking step; see [`EvalContext`]).
///
/// The result is a [`Cow`]: an identifier or `obj.field` access yields a borrow
/// into the bound context, and a computed result (arithmetic, a function call, an
/// array/object literal) yields an owned value.
fn eval_ir<'a>(expr: &Expr, ctx: &EvalContext<'a>) -> Result<Cow<'a, Value>, String> {
    match expr {
        // ── Literals ────────────────────────────────────────────────────
        Expr::Bool(b) => Ok(Cow::Owned(Value::Bool(*b))),
        Expr::Num(n) => Ok(Cow::Owned(to_json_number(*n))),
        Expr::Str(s) => Ok(Cow::Owned(Value::String(s.clone()))),
        Expr::Null => Ok(Cow::Owned(Value::Null)),

        // ── Identifiers & member access ─────────────────────────────────
        Expr::Ident(name) => resolve_ident(name, ctx),
        Expr::StaticMember { object, property } => {
            let obj = eval_ir(object, ctx)?;
            resolve_field(obj, property)
        }
        Expr::ComputedMember { object, index } => {
            let obj = eval_ir(object, ctx)?;
            let idx = eval_ir(index, ctx)?;
            resolve_index(obj, idx)
        }

        // ── Binary operators (inlined — no string indirection) ──────────
        Expr::Binary { op, left, right } => {
            let left = eval_ir(left, ctx)?;
            let right = eval_ir(right, ctx)?;
            match op {
                // Equality (loose and strict treated identically for JSON values)
                BinaryOperator::Equality | BinaryOperator::StrictEquality => {
                    Ok(Cow::Owned(Value::Bool(*left == *right)))
                }
                BinaryOperator::Inequality | BinaryOperator::StrictInequality => {
                    Ok(Cow::Owned(Value::Bool(*left != *right)))
                }

                // Numeric comparisons
                BinaryOperator::LessThan => cmp_binop!(left, right, |a, b| a < b).map(Cow::Owned),
                BinaryOperator::GreaterThan => {
                    cmp_binop!(left, right, |a, b| a > b).map(Cow::Owned)
                }
                BinaryOperator::LessEqualThan => {
                    cmp_binop!(left, right, |a, b| a <= b).map(Cow::Owned)
                }
                BinaryOperator::GreaterEqualThan => {
                    cmp_binop!(left, right, |a, b| a >= b).map(Cow::Owned)
                }

                // `"key" in object` — `"x" in null` is `null`, not `false`.
                BinaryOperator::In => match (&*left, &*right) {
                    (_, Value::Null) => Ok(Cow::Owned(Value::Null)),
                    (Value::String(key), Value::Object(map)) => {
                        Ok(Cow::Owned(Value::Bool(map.contains_key(key))))
                    }
                    _ => Ok(Cow::Owned(Value::Bool(false))),
                },

                // Arithmetic. `+` is overloaded: string concatenation when either side is a
                // string, numeric addition otherwise (`null + 1` stays `null`).
                BinaryOperator::Addition => match (&*left, &*right) {
                    (Value::Null, _) | (_, Value::Null) => Ok(Cow::Owned(Value::Null)),
                    (Value::String(_), _) | (_, Value::String(_)) => Ok(Cow::Owned(Value::String(
                        format!("{}{}", js_to_string(&left), js_to_string(&right)),
                    ))),
                    _ => numeric_binop!(left, right, |a, b| Some(a + b)).map(Cow::Owned),
                },
                BinaryOperator::Subtraction => {
                    numeric_binop!(left, right, |a, b| Some(a - b)).map(Cow::Owned)
                }
                BinaryOperator::Multiplication => {
                    numeric_binop!(left, right, |a, b| Some(a * b)).map(Cow::Owned)
                }
                BinaryOperator::Division => numeric_binop!(left, right, |a, b| if b == 0.0 {
                    None
                } else {
                    Some(a / b)
                })
                .map(Cow::Owned),
                BinaryOperator::Remainder => numeric_binop!(left, right, |a, b| if b == 0.0 {
                    None
                } else {
                    Some(a % b)
                })
                .map(Cow::Owned),
                // `**` is undocumented in the schema's operator table but used by
                // `rules.checks.micr.PixelSizeInconsistent` and `rules.checks.func.RepetitionTimeMismatch`.
                BinaryOperator::Exponential => {
                    numeric_binop!(left, right, |a, b| Some(a.powf(b))).map(Cow::Owned)
                }

                _ => Err(format!("Unsupported binary operator {op:?}")),
            }
        }

        // ── Logical operators ───────────────────────────────────────────
        // JavaScript semantics: short-circuit, and the *operand* is the result, not a boolean.
        // This is what makes `false && null` be `false` while `null && true` is `null`, and it
        // is how `null` propagates through `&&`/`||` without a special case.
        Expr::Logical { op, left, right } => {
            let left = eval_ir(left, ctx)?;
            match op {
                LogicalOperator::And => {
                    if left.is_truthy() {
                        eval_ir(right, ctx)
                    } else {
                        Ok(left)
                    }
                }
                LogicalOperator::Or => {
                    if left.is_truthy() {
                        Ok(left)
                    } else {
                        eval_ir(right, ctx)
                    }
                }
                _ => Err(format!("Unsupported logical operator {op:?}")),
            }
        }

        // ── Unary operators ─────────────────────────────────────────────
        Expr::Unary { op, argument } => match op {
            // `!null` is `true`, not `null` — negation always yields a boolean.
            UnaryOperator::LogicalNot => {
                let val = eval_ir(argument, ctx)?;
                Ok(Cow::Owned(Value::Bool(!val.is_truthy())))
            }
            UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus => {
                let val = eval_ir(argument, ctx)?;
                if val.is_null() {
                    return Ok(Cow::Owned(Value::Null));
                }
                let n = val
                    .coerce_f64()
                    .ok_or_else(|| format!("Cannot apply unary {op:?} to {}", *val))?;
                let n = if *op == UnaryOperator::UnaryNegation {
                    -n
                } else {
                    n
                };
                Ok(Cow::Owned(to_json_number(n)))
            }
            _ => Err(format!("Unsupported unary operator {op:?}")),
        },

        // ── Function calls ──────────────────────────────────────────────
        Expr::Call { name, args } => {
            // DSL functions take owned values, so collect the arguments. These are small (a
            // single field, a literal array) — large `dataset`/`schema` subtrees are reached
            // by identifier resolution, which borrows them.
            let args: Result<Vec<Value>, String> = args
                .iter()
                .map(|e| eval_ir(e, ctx).map(|c| c.into_owned()))
                .collect();
            eval_function(name, &args?, ctx).map(Cow::Owned)
        }

        // ── Array literals ──────────────────────────────────────────────
        Expr::Array(elems) => {
            let vals: Result<Vec<Value>, String> = elems
                .iter()
                .map(|e| eval_ir(e, ctx).map(|c| c.into_owned()))
                .collect();
            Ok(Cow::Owned(Value::Array(vals?)))
        }

        Expr::Object(props) => {
            let mut map = serde_json::Map::new();
            for (key, value) in props {
                map.insert(key.clone(), eval_ir(value, ctx)?.into_owned());
            }
            Ok(Cow::Owned(Value::Object(map)))
        }
    }
}

/// Resolve a bare identifier against the context, borrowing when present.
fn resolve_ident<'a>(name: &str, ctx: &EvalContext<'a>) -> Result<Cow<'a, Value>, String> {
    Ok(ctx
        .get(name)
        .map(Cow::Borrowed)
        .unwrap_or(Cow::Owned(Value::Null)))
}

/// Resolve a static member expression (`obj.field`), borrowing the field when the
/// object is itself borrowed.
///
/// Reading a field of `null` yields `null` rather than an error: the schema specifies
/// `null.anything ⇒ null` (bids-specification, `src/schema/README.md`, "The special value
/// `null`"), and `meta.expression_tests` asserts it. Selectors such as
/// `dataset.dataset_description.DatasetType == "raw"` rely on this when the dataset has no
/// `dataset_description`.
fn resolve_field<'a>(obj: Cow<'a, Value>, field: &str) -> Result<Cow<'a, Value>, String> {
    match obj {
        Cow::Borrowed(v) => match v {
            Value::Object(map) => Ok(map
                .get(field)
                .map(Cow::Borrowed)
                .unwrap_or(Cow::Owned(Value::Null))),
            Value::Null => Ok(Cow::Owned(Value::Null)),
            _ => Err(format!("Cannot read property '{}' of non-object", field)),
        },
        Cow::Owned(v) => match v {
            Value::Object(mut map) => Ok(Cow::Owned(map.remove(field).unwrap_or(Value::Null))),
            Value::Null => Ok(Cow::Owned(Value::Null)),
            _ => Err(format!("Cannot read property '{}' of non-object", field)),
        },
    }
}

/// Resolve a computed member expression (`obj[idx]`) — array element, object
/// value by key, or a character of a string. The result is owned; an indexed
/// element is typically a scalar, so cloning it costs little.
fn resolve_index<'a>(obj: Cow<'a, Value>, idx: Cow<'a, Value>) -> Result<Cow<'a, Value>, String> {
    // `null[0]` is `null`, mirroring `null.anything`.
    if obj.is_null() {
        return Ok(Cow::Owned(Value::Null));
    }
    if idx.is_null() {
        return Ok(Cow::Owned(Value::Null));
    }
    match (&*obj, &*idx) {
        (Value::Array(arr), Value::Number(i)) if i.is_i64() => {
            let num = i.as_i64().unwrap();
            let pos = if num < 0 {
                (arr.len() as i64 + num) as usize
            } else {
                num as usize
            };
            Ok(Cow::Owned(arr.get(pos).cloned().unwrap_or(Value::Null)))
        }
        (Value::Object(map), Value::String(key)) => {
            Ok(Cow::Owned(map.get(key).cloned().unwrap_or(Value::Null)))
        }
        (Value::String(s), Value::Number(i)) if i.is_i64() => Ok(Cow::Owned(
            s.chars()
                .nth(i.as_i64().unwrap() as usize)
                .map(|c| Value::String(c.to_string()))
                .unwrap_or(Value::Null),
        )),
        _ => Err("Invalid index access".to_string()),
    }
}

// ============================================================================
// DSL Functions
// ============================================================================

/// Dispatch a BIDS-DSL function call to its Rust implementation.
fn eval_function(name: &str, args: &[Value], ctx: &EvalContext) -> Result<Value, String> {
    match name {
        "length" => func_length(args),
        "count" => func_count(args),
        "index" => func_index(args),
        "intersects" => func_intersects(args),
        "match" => func_match(args),
        "type" => func_type(args),
        "min" => func_min(args),
        "max" => func_max(args),
        "substr" => func_substr(args),
        "sorted" => func_sorted(args),
        "unique" => func_unique(args),
        "allequal" => func_allequal(args),
        "exists" => func_exists(args, ctx),
        _ => Err(format!("Unknown function: {}", name)),
    }
}

/// `length(x)` — length of an array, string, or object (key count).
fn func_length(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 1, "length");
    propagate_null!(args);
    match &args[0] {
        Value::Array(a) => Ok(serde_json::json!(a.len() as i64)),
        // UTF-16 code units, not bytes. This module is the counterpart to the reference TS
        // validator, whose `.length` is a UTF-16 count, and the schema pins `length` only for
        // arrays and null — so `s.len()` was unconstrained upstream and wrong against the thing
        // it mirrors. It also disagreed with this module's own `substr` and `[i]`, which index
        // by `chars()`: the function that measured a string and the ones that cut it were in
        // different units, and every case that would have shown it was ASCII.
        Value::String(s) => Ok(serde_json::json!(s.encode_utf16().count() as i64)),
        Value::Object(m) => Ok(serde_json::json!(m.len() as i64)),
        _ => Ok(Value::Null),
    }
}

/// `count(array, value)` — number of elements in `array` equal to `value`.
fn func_count(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 2, "count");
    propagate_null!(args);
    if let Value::Array(arr) = &args[0] {
        let count = arr.iter().filter(|v| *v == &args[1]).count();
        Ok(serde_json::json!(count as i64))
    } else {
        Ok(Value::Null)
    }
}

/// `index(array, value)` — index of the first occurrence of `value` in `array`.
fn func_index(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 2, "index");
    propagate_null!(args);
    if let Value::Array(arr) = &args[0]
        && let Some(pos) = arr.iter().position(|v| v == &args[1])
    {
        return Ok(serde_json::json!(pos as i64));
    }
    Ok(Value::Null)
}

/// `intersects(a, b)` — return overlapping elements, or `false` if none.
fn func_intersects(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 2, "intersects");
    // A null operand means "no shared values", not "unknown": `intersects([], null) == false`
    // (`meta.expression_tests`).
    if args.iter().any(|a| a.is_null()) {
        return Ok(Value::Bool(false));
    }
    // Tolerate single (non-array) values by treating them as one-element arrays, matching the
    // TS validator's `intersects`.
    let as_vec = |v: &Value| -> Vec<Value> {
        match v {
            Value::Array(a) => a.clone(),
            other => vec![other.clone()],
        }
    };
    let a = as_vec(&args[0]);
    let b = as_vec(&args[1]);
    let intersection: Vec<Value> = a.iter().filter(|v| b.contains(v)).cloned().collect();
    if intersection.is_empty() {
        Ok(Value::Bool(false))
    } else {
        Ok(Value::Array(intersection))
    }
}

fn get_or_compile_regex(pattern: &str) -> Result<regex::Regex, String> {
    static REGEX_CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, regex::Regex>>,
    > = std::sync::OnceLock::new();
    let cache = REGEX_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    let mut map = cache.lock().unwrap();
    if let Some(re) = map.get(pattern) {
        return Ok(re.clone());
    }

    let re =
        regex::Regex::new(pattern).map_err(|e| format!("Invalid regex '{}': {}", pattern, e))?;
    map.insert(pattern.to_string(), re.clone());
    Ok(re)
}

/// `match(string, pattern)` — test a regex pattern against a string.
fn func_match(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 2, "match");
    // Asymmetric, per `meta.expression_tests`: a null subject is unknown (`match(null, p)` is
    // `null`), but a null pattern matches nothing (`match('string', null)` is `false`).
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    if args[1].is_null() {
        return Ok(Value::Bool(false));
    }
    if let (Value::String(s), Value::String(pattern)) = (&args[0], &args[1]) {
        let re = get_or_compile_regex(pattern)?;
        Ok(Value::Bool(re.is_match(s)))
    } else {
        Ok(Value::Null)
    }
}

/// `type(value)` — return the JavaScript-style type name.
fn func_type(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 1, "type");
    Ok(Value::String(args[0].type_name().to_string()))
}

/// Shared implementation for `min` and `max` — fold an array of numbers.
///
/// A scalar argument is treated as a one-element array (`min(42) == 42`), per the schema's
/// own conformance cases in `meta.expression_tests`. Non-numeric elements (e.g. `"n/a"`) are
/// skipped, so `min([-1, "n/a", 1]) == -1`.
fn aggregate_array<F>(args: &[Value], name: &str, agg_fn: F) -> Result<Value, String>
where
    F: Fn(f64, f64) -> f64,
{
    require_args!(args, 1, name);
    propagate_null!(args);
    let result = match &args[0] {
        Value::Array(arr) => arr.iter().filter_map(|v| v.coerce_f64()).reduce(agg_fn),
        scalar => scalar.coerce_f64(),
    };
    Ok(result.map(|n| serde_json::json!(n)).unwrap_or(Value::Null))
}

/// `min(array)` — smallest numeric element.
fn func_min(args: &[Value]) -> Result<Value, String> {
    aggregate_array(args, "min", f64::min)
}

/// `max(array)` — largest numeric element.
fn func_max(args: &[Value]) -> Result<Value, String> {
    aggregate_array(args, "max", f64::max)
}

/// `substr(string, start, end)` — substring by character indices, both clamped to the string.
///
/// Clamping is not an invention: the schema's own `substr('string', 0, 20) == 'string'` requires
/// an `end` past the last character to mean "the end". The same rule is applied to the other
/// three ways an index can fall outside — a negative bound, and an `end` before `start` — for
/// which the schema has no case and the spec no prose. Both used to reach `end_idx - start_idx`
/// on `usize`, so `substr(s, 2, 1)` and any negative bound aborted the process in a debug build
/// and returned a wrong string in a release one.
///
/// Clamping rather than `null` deliberately, and the reason is this module's own hazard: an
/// `Err` or a `null` out of a selector is read as "this rule does not apply"
/// ([`do_selectors_select`]), so answering an out-of-range span with `null` would silently
/// switch off the rule that asked. An empty string is a value the selector can go on to test.
fn func_substr(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 3, "substr");
    propagate_null!(args);
    let (Value::String(s), Value::Number(start), Value::Number(end)) =
        (&args[0], &args[1], &args[2])
    else {
        return Ok(Value::Null);
    };
    let (Some(start), Some(end)) = (start.as_i64(), end.as_i64()) else {
        return Ok(Value::Null);
    };

    // Character indices, matching `resolve_index`; `len` is therefore a char count, not
    // `s.len()`.
    let len = s.chars().count() as i64;
    let start = start.clamp(0, len) as usize;
    let end = end.clamp(0, len) as usize;

    Ok(Value::String(
        s.chars()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect(),
    ))
}

/// `sorted(array[, method])` — return a sorted copy.
///
/// `method` is one of `"numeric"`, `"lexical"`, or `"default"` (try numeric,
/// fall back to lexical).
fn func_sorted(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 1, 2, "sorted");
    propagate_null!(args);
    let method = args.get(1).and_then(|v| v.as_str()).unwrap_or("default");

    if let Value::Array(arr) = &args[0] {
        let mut sorted = arr.clone();
        match method {
            "numeric" => {
                sorted.sort_by(|a, b| {
                    let af = a.coerce_f64().unwrap_or(f64::NAN);
                    let bf = b.coerce_f64().unwrap_or(f64::NAN);
                    af.partial_cmp(&bf).unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            "lexical" => {
                sorted.sort_by_key(value_to_sort_string);
            }
            _ => {
                // Default is type-determined, not parse-determined: numeric strings still sort
                // lexically (`sorted(["1","2","5","10"]) == ["1","10","2","5"]`). Only actual
                // JSON numbers sort numerically.
                sorted.sort_by(|a, b| match (a, b) {
                    (Value::Number(_), Value::Number(_)) => {
                        let (af, bf) = (a.coerce_f64(), b.coerce_f64());
                        match (af, bf) {
                            (Some(af), Some(bf)) => {
                                af.partial_cmp(&bf).unwrap_or(std::cmp::Ordering::Equal)
                            }
                            _ => std::cmp::Ordering::Equal,
                        }
                    }
                    _ => value_to_sort_string(a).cmp(&value_to_sort_string(b)),
                });
            }
        }
        Ok(Value::Array(sorted))
    } else {
        Ok(Value::Null)
    }
}

/// `unique(array)` — return deduplicated elements preserving first occurrence.
fn func_unique(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 1, "unique");
    propagate_null!(args);
    if let Value::Array(arr) = &args[0] {
        let mut result = Vec::new();
        for v in arr {
            if !result.contains(v) {
                result.push(v.clone());
            }
        }
        Ok(Value::Array(result))
    } else {
        Ok(Value::Null)
    }
}

/// `allequal(a, b)` — true iff two arrays have identical elements in order.
fn func_allequal(args: &[Value]) -> Result<Value, String> {
    require_args!(args, 2, "allequal");
    // `allequal([], null) == false` (`meta.expression_tests`) — a null operand is unequal,
    // not unknown.
    match (&args[0], &args[1]) {
        (Value::Array(a), Value::Array(b)) => Ok(Value::Bool(a == b)),
        _ => Ok(Value::Bool(false)),
    }
}

/// `exists(path, rule)` — how many of the paths (one, or an array of them) the dataset has. `rule`
/// says what a path is relative to, or that it is a BIDS URI.
fn func_exists(args: &[Value], ctx: &EvalContext) -> Result<Value, String> {
    require_args!(args, 2, "exists");
    // `exists` counts files, so a null operand names no files: the count is 0, not null
    // (`meta.expression_tests`).
    if args.iter().any(|a| a.is_null()) {
        return Ok(serde_json::json!(0));
    }
    let Value::String(rule) = &args[1] else {
        return Ok(Value::Null);
    };
    let paths: &[Value] = match &args[0] {
        Value::String(_) => &args[..1],
        Value::Array(paths) => paths,
        _ => return Ok(Value::Null),
    };

    let tree = &ctx.dataset["tree"];
    let links = &ctx.dataset["dataset_description"]["DatasetLinks"];
    // Whether the dataset has `path`, which is relative to `dir` but may also start with it.
    let in_dataset = |dir: &str, path: &str| {
        let path = path.strip_prefix('/').unwrap_or(path);
        let dir = if path.starts_with(dir) { "" } else { dir };
        tree.get(format!("/{dir}{path}")).is_some()
    };
    let exists = |path: &&str| match rule.as_str() {
        // `bids:<name>:<path>`, where an empty name stands for this dataset. What another one has
        // can't be checked, only that `DatasetLinks` names it.
        "bids-uri" => match path.splitn(3, ':').collect::<Vec<_>>()[..] {
            ["bids", "", path] => in_dataset("", path),
            ["bids", name, _] => links.get(name).is_some(),
            _ => false,
        },
        "stimuli" => in_dataset("stimuli/", path),
        "subject" => match ctx.file["entities"]["subject"].as_str() {
            Some(label) => in_dataset(&format!("sub-{label}/"), path),
            None => in_dataset("", path),
        },
        "file" if !path.starts_with('/') => {
            let file = ctx.file["path"].as_str().unwrap_or_default();
            let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir);
            tree.get(format!("{dir}/{path}")).is_some()
        }
        _ => in_dataset("", path),
    };
    let count = paths
        .iter()
        .filter_map(Value::as_str)
        .filter(exists)
        .count();
    Ok(serde_json::json!(count))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy;
    use proptest::prelude::*;
    use rstest::rstest;
    use serde_json::json;

    static NULL: Value = Value::Null;

    fn empty_ctx() -> Value {
        serde_json::json!({})
    }

    /// Wrap a plain per-file JSON value as an [`EvalContext`] for tests (the
    /// shared `dataset`/`schema`/`subject` identifiers resolve to null).
    fn ec(v: &Value) -> EvalContext<'_> {
        EvalContext::file_only(v, &NULL)
    }

    /// A regex escape in a selector is written with **one** backslash, and writing two
    /// silently produces a pattern that never matches.
    ///
    /// `compile_uncached` doubles every backslash before handing the source to the JS
    /// parser, precisely so the parser's own string-literal unescaping gives the regex back
    /// what the author wrote (`\S` would otherwise decode to a bare `S`). An author who
    /// pre-doubles defeats that: `"\\.touch$"` survives as the regex `\\.` — a literal
    /// backslash followed by any character — which is a perfectly valid regex that matches
    /// no path bidslake will ever see.
    ///
    /// Nothing catches that. The expression compiles, the rule loads, the selector evaluates
    /// to `false` forever, and the only symptom is a rule that appears to do nothing. It
    /// cost an hour once; this is here so it costs a test failure instead.
    ///
    /// Note the neighbouring convention that differs: a term map's `Template` is compiled as
    /// a regex *directly*, with no doubling, so it takes the escape as written.
    #[test]
    fn one_backslash_is_the_regex_escape_two_is_a_literal_backslash() {
        let path = serde_json::json!({ "path": "/sub-01_ses-V1/touch/segstats.touch" });
        let ctx = ec(&path);

        // One backslash: `\.` reaches the regex engine as an escaped dot.
        assert_eq!(
            evaluate(r#"match(path, "\.touch$")"#, &ctx),
            Ok(Value::Bool(true)),
            "a single backslash must survive as a regex escape"
        );

        // Two: `\\.` reaches it as a literal backslash, and matches nothing.
        assert_eq!(
            evaluate(r#"match(path, "\\.touch$")"#, &ctx),
            Ok(Value::Bool(false)),
            "a pre-doubled backslash matches a literal backslash, not a dot"
        );

        // The escape is doing real work: without it the dot is `any character`, so a path
        // that has some *other* character there still matches. This is what makes the
        // mistake hard to see -- both spellings are valid regexes.
        let other = serde_json::json!({ "path": "/sub-01/touchXtouch" });
        assert_eq!(
            evaluate(r#"match(path, ".touch$")"#, &ec(&other)),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            evaluate(r#"match(path, "\.touch$")"#, &ec(&other)),
            Ok(Value::Bool(false))
        );
    }

    /// Ordering comparisons coerce `null` to `0`, as JavaScript does — they neither propagate
    /// null nor uniformly return `false`.
    ///
    /// `meta.expression_tests` has no ordering-with-null case, so the generated conformance
    /// suite cannot catch a regression here; this test stands in for it. Getting this wrong in
    /// either direction is observable on real datasets:
    ///   - blanket `false` fires `SUSPICIOUS_NEGATIVE_EVENT_ONSET` on every events.tsv that has
    ///     no `onset` column (`min(columns.onset) >= -60`);
    ///   - propagating null suppresses `TOO_FEW_AUTHORS` when `Authors` is absent
    ///     (`length(json.Authors) > 1`).
    ///
    /// bids-specification's prose claims ordering behaves like `==` here. It does not; see
    /// bids-specification#2149.
    #[rstest]
    #[case("null > 1", false)]
    #[case("null >= -60", true)]
    #[case("null < 1", true)]
    #[case("null <= -60", false)]
    // Absent Authors ⇒ TOO_FEW_AUTHORS fires.
    #[case::absent_authors("length(json.Authors) > 1", false)]
    // Absent onset column ⇒ no warning.
    #[case::absent_onset_min("min(columns.onset) >= -60", true)]
    #[case::absent_onset_max("max(columns.onset) < 2678400", true)]
    // Non-numeric operands compare false, like NaN in JS.
    #[case::non_numeric_gt("\"n/a\" > 1", false)]
    #[case::non_numeric_le("\"n/a\" <= 1", false)]
    fn ordering_comparisons_coerce_null_to_zero(#[case] expr: &str, #[case] want: bool) {
        let v = empty_ctx();

        let got = evaluate(expr, &ec(&v)).unwrap();

        assert_eq!(got, Value::Bool(want), "`{expr}` should be {want}");
    }

    /// A name counts wherever it appears, and only names do: `length` is a function, `datatypes`
    /// a field read off `dataset`, and `"dataset"` a string.
    #[rstest]
    #[case::comparison(r#"datatype == "fmap""#, &["datatype"])]
    #[case::array_and_strings(r#"intersects([suffix], ["phase1", "phase2"])"#, &["suffix"])]
    #[case::member(r#"intersects(dataset.datatypes, ["meg"])"#, &["dataset"])]
    #[case::index("sidecar[suffix]", &["sidecar", "suffix"])]
    #[case::negation(r#"!("task" in entities)"#, &["entities"])]
    #[case::logic("entities.atlas && length(json.Authors) > 1", &["entities", "json"])]
    #[case::object("type({a: suffix})", &["suffix"])]
    #[case::no_names("exists('genetic_info.json', 'dataset')", &[])]
    fn identifiers_are_the_names_an_expression_reads(#[case] expr: &str, #[case] want: &[&str]) {
        let got = identifiers(expr).unwrap();

        assert_eq!(got.iter().map(String::as_str).collect::<Vec<_>>(), want);
    }

    #[test]
    fn identifiers_of_an_unreadable_expression_are_an_error() {
        assert!(identifiers("datatype ==").is_err());
    }

    #[test]
    fn test_literal_expressions() {
        assert_eq!(
            evaluate("42", &ec(&empty_ctx())).unwrap(),
            serde_json::json!(42)
        );
        assert_eq!(
            evaluate("4.13", &ec(&empty_ctx())).unwrap(),
            serde_json::json!(4.13)
        );
        assert_eq!(
            evaluate("\"hello\"", &ec(&empty_ctx())).unwrap(),
            Value::String("hello".to_string())
        );
        assert_eq!(
            evaluate("true", &ec(&empty_ctx())).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(evaluate("null", &ec(&empty_ctx())).unwrap(), Value::Null);
    }

    #[test]
    fn test_comparison_operators() {
        let ctx = serde_json::json!({ "suffix": "T1w" });
        assert!(evaluate_bool("suffix == \"T1w\"", &ec(&ctx)).unwrap());
        assert!(!evaluate_bool("suffix == \"bold\"", &ec(&ctx)).unwrap());
        assert!(evaluate_bool("suffix != \"bold\"", &ec(&ctx)).unwrap());
    }

    #[test]
    fn test_in_operator() {
        let ctx = serde_json::json!({
            "sidecar": { "Units": "mm", "RepetitionTime": 2.0 }
        });
        assert!(evaluate_bool("\"Units\" in sidecar", &ec(&ctx)).unwrap());
        assert!(!evaluate_bool("\"Missing\" in sidecar", &ec(&ctx)).unwrap());
    }

    #[test]
    fn test_logical_operators() {
        let ctx = serde_json::json!({ "a": true, "b": false });
        assert!(!evaluate_bool("a && b", &ec(&ctx)).unwrap());
        assert!(evaluate_bool("a || b", &ec(&ctx)).unwrap());
        assert!(evaluate_bool("!b", &ec(&ctx)).unwrap());
    }

    #[test]
    fn test_null_propagation() {
        let ctx = empty_ctx();
        assert_eq!(evaluate("missing_var", &ec(&ctx)).unwrap(), Value::Null);
        assert_eq!(
            evaluate("missing_var == 5", &ec(&ctx)).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(evaluate("missing_var + 5", &ec(&ctx)).unwrap(), Value::Null);
    }

    #[test]
    fn test_dot_access() {
        let ctx = serde_json::json!({
            "sidecar": { "RepetitionTime": 2.0 },
            "nifti_header": { "dim": [4, 2, 2, 2, 2, 1, 1, 1] }
        });
        assert_eq!(
            evaluate("sidecar.RepetitionTime", &ec(&ctx)).unwrap(),
            serde_json::json!(2.0)
        );
        assert_eq!(evaluate("sidecar.Missing", &ec(&ctx)).unwrap(), Value::Null);
        assert!(evaluate_bool("nifti_header != null", &ec(&ctx)).unwrap());
        assert!(!evaluate_bool("nifti_header.dim[0] == 3", &ec(&ctx)).unwrap());
    }

    #[test]
    fn test_type_function() {
        let ctx = serde_json::json!({
            "str_var": "hello",
            "int_var": 42,
            "bool_var": true,
            "arr_var": [1, 2, 3],
            "obj_var": { "a": 1 }
        });
        assert_eq!(
            evaluate("type(str_var)", &ec(&ctx)).unwrap(),
            Value::String("string".to_string())
        );
        assert_eq!(
            evaluate("type(int_var)", &ec(&ctx)).unwrap(),
            Value::String("number".to_string())
        );
        assert_eq!(
            evaluate("type(bool_var)", &ec(&ctx)).unwrap(),
            Value::String("boolean".to_string())
        );
        assert_eq!(
            evaluate("type(arr_var)", &ec(&ctx)).unwrap(),
            Value::String("array".to_string())
        );
        assert_eq!(
            evaluate("type(obj_var)", &ec(&ctx)).unwrap(),
            Value::String("object".to_string())
        );
        assert_eq!(
            evaluate("type(missing_var)", &ec(&ctx)).unwrap(),
            Value::String("null".to_string())
        );
    }

    // `test_bundled_schema_expressions` lived here, walking `rules` two levels deep and running
    // the oxc parser over what it found. Two levels is not deep enough: it reached 37 of the
    // schema's 1043 selectors and none of its 158 checks. `every_schema_expression_evaluates`
    // in tests/expression_conformance.rs recurses the whole tree, and calls the crate's own
    // `evaluate` — so it parses the same expressions through the same parser, in the
    // backslash-doubled form production actually compiles, and then evaluates them too.

    /// What an index outside the string means, which the schema does not say.
    ///
    /// `substr('string', 0, 20) == 'string'` is upstream, so clamping `end` past the last
    /// character is settled. These are the three neighbouring shapes upstream has no case for,
    /// and the property that found them cannot state the choice — it only says nothing panics.
    /// Clamped to the string, no swap: `substring`'s argument-swap is the more surprising
    /// invention, and `null` would silently disable the rule doing the asking.
    #[rstest]
    #[case::end_before_start("substr('string', 4, 1)", "")]
    #[case::negative_start("substr('string', -2, 3)", "str")]
    #[case::negative_end("substr('string', 1, -1)", "")]
    #[case::both_past_the_end("substr('string', 20, 30)", "")]
    fn an_out_of_range_substr_span_clamps_to_the_string(
        #[case] expression: &str,
        #[case] expected: &str,
    ) {
        let got = evaluate(expression, &ec(&Value::Null));

        assert_eq!(got, Ok(Value::String(expected.to_string())));
    }

    /// The rule says what a path is relative to.
    ///
    /// Of another dataset, only the name in `DatasetLinks` is known here. So a BIDS URI with that
    /// name counts, whatever its path is.
    #[rstest]
    #[case::uri("bids::sub-01/anat/sub-01_T1w.nii", "bids-uri", 1)]
    #[case::uri_of_a_missing_file("bids::sub-01/anat/sub-01_T2w.nii", "bids-uri", 0)]
    #[case::uri_of_a_linked_dataset("bids:source:sub-09/x.nii", "bids-uri", 1)]
    #[case::uri_of_an_unknown_dataset("bids:other:sub-01/anat/sub-01_T1w.nii", "bids-uri", 0)]
    #[case::uri_without_its_second_colon("bids:sub-01/anat/sub-01_T1w.nii", "bids-uri", 0)]
    #[case::uri_by_another_rule("bids::sub-01/anat/sub-01_T1w.nii", "dataset", 0)]
    #[case::path_by_the_rule_for_uris("sub-01/anat/sub-01_T1w.nii", "bids-uri", 0)]
    #[case::in_the_dataset("sub-01/anat/sub-01_T1w.nii", "dataset", 1)]
    #[case::from_the_root("/sub-01/anat/sub-01_T1w.nii", "dataset", 1)]
    #[case::in_the_subject("anat/sub-01_T1w.nii", "subject", 1)]
    #[case::subject_written_out("sub-01/anat/sub-01_T1w.nii", "subject", 1)]
    #[case::in_the_subject_after_two_slashes("//anat/sub-01_T1w.nii", "subject", 0)]
    #[case::in_stimuli("cat.png", "stimuli", 1)]
    #[case::stimuli_written_out("stimuli/cat.png", "stimuli", 1)]
    #[case::beside_the_file("anat/sub-01_T1w.nii", "file", 1)]
    #[case::not_beside_the_file("sub-01/anat/sub-01_T1w.nii", "file", 0)]
    #[case::beside_the_file_but_from_the_root("/sub-01/anat/sub-01_T1w.nii", "file", 1)]
    fn exists_looks_a_path_up_where_its_rule_says(
        #[case] path: &str,
        #[case] rule: &str,
        #[case] expected: u8,
    ) {
        let dataset = json!({
            "dataset_description": { "DatasetLinks": { "source": "../../" } },
            "tree": {
                "/sub-01/anat/sub-01_T1w.nii": null,
                "/stimuli/cat.png": null,
            },
        });
        let file = json!({ "path": "/sub-01/sub-01_scans.tsv", "entities": { "subject": "01" } });
        let ctx = EvalContext::new(&file, &dataset, &NULL, &NULL);

        let got = evaluate(&format!("exists('{path}', '{rule}')"), &ctx);

        assert_eq!(got, Ok(json!(expected)));
    }

    /// A file of no subject, such as that of a template, names other files from the root.
    #[test]
    fn exists_looks_from_the_root_for_a_file_of_no_subject() {
        let dataset = json!({ "tree": { "/tpl-X/anat/tpl-X_T1w.nii": null } });
        let file = json!({ "path": "/tpl-X/anat/tpl-X_epi.nii", "entities": { "template": "X" } });
        let ctx = EvalContext::new(&file, &dataset, &NULL, &NULL);

        let got = evaluate("exists('tpl-X/anat/tpl-X_T1w.nii', 'subject')", &ctx);

        assert_eq!(got, Ok(json!(1)));
    }

    proptest! {
        // 64 rather than the default 256: every case allocates an oxc arena and parses, and
        // this is a debug build. The generator reaches the arithmetic quickly enough that the
        // extra cases buy little.
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        /// `evaluate` is total: any selector source either evaluates or returns `Err`.
        ///
        /// Selectors are **user-authored** — they arrive on `--overlay`, `--adapter` and in a
        /// dataset's own `.bidslake/ingestion.json` — so a panic here is reachable from input
        /// bidslake does not control. `every_schema_expression_evaluates` covers the *bundled*
        /// schema's 1043 selectors, which are by construction the ones already known to work.
        ///
        /// There is no `prop_assert!`: the law is the absence of a panic, and the failure mode
        /// is the test aborting. That is a failure the test can have — it had it when this was
        /// written, on `substr`'s `usize` subtraction — not a vacuous pass.
        #[test]
        fn evaluate_is_total_over_arbitrary_selector_source(
            source in strategy::dsl_expression()
        ) {
            let ctx = json!({ "path": "/sub-01/anat/sub-01_T1w.nii.gz", "suffix": "T1w" });

            let _ = evaluate(&source, &ec(&ctx));
        }

        /// `substr` is total for any index pair, including a backwards one.
        ///
        /// Targeted rather than left to the sweep above: reaching `substr` with two numeric
        /// arguments through the general grammar takes on the order of 10^5 cases, so the sweep
        /// is a net for shapes nobody predicted and this is the one for the arithmetic. `end <
        /// start` is not exotic — it is what a selector computing its bounds produces the first
        /// time the bounds cross.
        #[test]
        fn substr_is_total_over_any_index_pair(
            s in "[a-z]{0,8}",
            start in -4i64..8,
            end in -4i64..8,
        ) {
            let ctx = json!({ "s": s });

            let _ = evaluate(&format!("substr(s, {start}, {end})"), &ec(&ctx));
        }

        /// `length` counts a string the way the evaluator it mirrors does.
        ///
        /// The module documents itself as the Rust counterpart to the reference TS validator,
        /// whose `.length` is UTF-16 code units. `func_length` returns `s.len()` — *bytes* —
        /// which agrees only while the input stays ASCII, as every hand-written case was.
        ///
        /// This also makes `length` disagree with its own neighbours: `substr` and `[i]` index
        /// by `chars()`, so on non-ASCII the function that measures a string and the functions
        /// that cut it are using different units.
        #[test]
        fn length_counts_a_string_in_the_units_the_reference_validator_uses(
            s in "[a-zé\u{4e2d}\u{1f600}]{0,10}"
        ) {
            let expected = s.encode_utf16().count() as i64;
            let ctx = json!({ "s": s });

            let measured = evaluate("length(s)", &ec(&ctx));

            prop_assert_eq!(measured, Ok(Value::Number(expected.into())));
        }
    }
}
