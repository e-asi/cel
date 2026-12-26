use super::*;
use crate::bitwise::Bitwise;
use crate::narrow::{NarrowInt, integer_literal};
use crate::wide::{self, WideInt, WideValue};

pub const CONSTANT_PREFIX: &str = "__cel_const_";

pub fn constant_name(symbol: &str) -> Option<&str> {
    symbol.strip_prefix(CONSTANT_PREFIX)
}

fn kind(name: &str) -> Type {
    Type { name: name.to_owned(), arguments: vec![] }
}

fn integer_type(ty: &Type) -> bool {
    ty.arguments.is_empty() && (matches!(ty.name.as_str(), "i64" | "u64") || NarrowInt::from_name(&ty.name).is_some())
}

fn integer_value(value: i128, ty: &Type) -> Result<Expr, String> {
    match ty.name.as_str() {
        "i64" => i64::try_from(value).ok().map(Expr::Integer),
        "u64" => u64::try_from(value).ok().map(Expr::UnsignedInteger),
        name => NarrowInt::from_name(name).filter(|width| width.contains(value)).map(|_| Expr::Integer(value as i64)),
    }.ok_or_else(|| format!("integer constant {value} does not fit {}", ty.name))
}

fn wide_expr(value: WideValue) -> Expr {
    match value {
        WideValue::I128(value) if value < 0 => Expr::Unary {
            operator: "-".into(), operand: Box::new(Expr::WideInteger(value.unsigned_abs())),
        },
        WideValue::I128(value) => Expr::WideInteger(value as u128),
        WideValue::U128(value) => Expr::WideInteger(value),
    }
}

impl Parser<'_> {
    pub(super) fn constant_decl(&mut self) -> Result<Function, Diagnostic> {
        let name = self.name()?;
        if self.constants.contains_key(&name) {
            return self.fail(format!("duplicate constant {name}"));
        }
        let ty = if self.eat(":") {
            let ty = self.ty()?;
            Some(type_aliases::constant_type(&ty, self.prior_aliases.iter().chain(&self.aliases))
                .map_err(|message| Diagnostic { span: self.current().span.clone(), message })?)
        } else { None };
        self.expect("=")?;
        let expr = self.expression(0)?;
        self.expect_decl_period("const declaration")?;
        let (ty, value) = self.fold_constant(&expr, ty.as_ref()).map_err(|message| Diagnostic {
            span: self.current().span.clone(), message,
        })?;
        let function = Function {
            name: format!("{CONSTANT_PREFIX}{name}"), type_params: vec![], type_bounds: vec![],
            where_clause: vec![], is_async: false, public: true, message_id: None,
            params: vec![], output: Some(ty), body: vec![Statement::Return(Some(value))],
        };
        self.constants.insert(name, function.clone());
        Ok(function)
    }

    fn fold_constant(&self, expr: &Expr, expected: Option<&Type>) -> Result<(Type, Expr), String> {
        if let Expr::Group(inner) = expr {
            return self.fold_constant(inner, expected);
        }
        if let Expr::Unary { operator, operand } = expr {
            if let Some(target) = crate::narrow::typed_int_literal_target(operator) {
                if let Some(exp) = expected {
                    if exp.name != target || !exp.arguments.is_empty() {
                        return Err(format!("constant expects {}, got {target}", exp.name));
                    }
                }
                let target_ty = kind(target);
                return self.fold_constant(operand, Some(&target_ty));
            }
        }
        let width = match expected {
            Some(ty) => WideInt::from_name(&ty.name),
            None => wide::inferred_kind(expr),
        };
        if let Some(width) = width.filter(|_| wide::is_literal(expr)) {
            return wide::literal(width, expr).map(|value| (kind(width.name()), wide_expr(value)))
                .ok_or_else(|| format!("constant does not fit {}", width.name()));
        }
        let (ty, value) = if let Some(number) = integer_literal(expr) {
            let ty = expected.filter(|ty| integer_type(ty)).cloned()
                .unwrap_or_else(|| kind(if matches!(expr, Expr::UnsignedInteger(_)) { "u64" } else { "i64" }));
            let value = integer_value(number, &ty)?;
            (ty, value)
        } else { match expr {
            Expr::Boolean(value) => (kind("bool"), Expr::Boolean(*value)),
            Expr::String(value) => (kind("String"), Expr::String(value.clone())),
            Expr::Atom(value) => (kind("atom"), Expr::Atom(value.clone())),
            Expr::Char(value) => (kind("char"), Expr::Char(*value)),
            Expr::Float(text) => {
                use crate::float::FloatKind;
                let width = expected.and_then(|ty| FloatKind::from_name(&ty.name)).unwrap_or(FloatKind::F64);
                if width.parse_literal(text).is_none() {
                    return Err(format!("floating-point constant does not fit {}", width.name()));
                }
                (kind(width.name()), expr.clone())
            }
            Expr::Call { callee, arguments } if arguments.is_empty() => {
                let Expr::Variable(symbol) = callee.as_ref() else { return Err("const requires a compile-time expression".into()); };
                let getter = crate::constant_name(symbol)
                    .and_then(|name| self.constants.get(name))
                    .filter(|function| function.name == *symbol)
                    .ok_or("const cannot call a function")?;
                let [Statement::Return(Some(value))] = getter.body.as_slice() else { return Err("invalid constant definition".into()); };
                (getter.output.clone().ok_or("missing constant type")?, value.clone())
            }
            Expr::Unary { operator, operand } if operator == "!" => {
                let (_, value) = self.fold_constant(operand, Some(&kind("bool")))?;
                let Expr::Boolean(value) = value else { return Err("const not requires bool".into()); };
                (kind("bool"), Expr::Boolean(!value))
            }
            Expr::Unary { operator, operand } if operator == "bnot" => {
                let (ty, value) = self.fold_constant(operand, expected)?;
                let value = if let Some(kind) = WideInt::from_name(&ty.name) {
                    match wide::literal(kind, &value) {
                        Some(WideValue::I128(value)) => wide_expr(WideValue::I128(!value)),
                        Some(WideValue::U128(value)) => wide_expr(WideValue::U128(!value)),
                        None => return Err("const bnot requires an integer".into()),
                    }
                } else {
                    let value = integer_literal(&value).ok_or("const bnot requires an integer")?;
                    let width = NarrowInt::from_name(&ty.name).map_or(64, NarrowInt::bits);
                    let bits = crate::bitwise::complement(value as u128, width);
                    let value = if ty.name.starts_with('i') { Bitwise::sign_extend(bits, width) } else { bits as i128 };
                    integer_value(value, &ty)?
                };
                (ty, value)
            }
            Expr::Unary { operator, operand } if operator == "-" => {
                let (ty, value) = self.fold_constant(operand, expected)?;
                let value = if let Some(width) = WideInt::from_name(&ty.name) {
                    let Some(WideValue::I128(value)) = wide::literal(width, &value) else {
                        return Err("const negation requires a signed number".into());
                    };
                    wide_expr(WideValue::I128(value.checked_neg().ok_or("constant arithmetic overflow")?))
                } else if let Expr::Float(text) = value {
                    Expr::Float(text.strip_prefix('-').map_or_else(|| format!("-{text}"), str::to_owned))
                } else {
                    let value = integer_literal(&value).and_then(i128::checked_neg).ok_or("const negation requires a number")?;
                    integer_value(value, &ty)?
                };
                (ty, value)
            }
            Expr::Binary { operator, left, right } => {
                let arithmetic = matches!(operator.as_str(), "+" | "-" | "*" | "/" | "%") || Bitwise::from_operator(operator).is_some();
                let hint = expected.filter(|ty| arithmetic && (integer_type(ty)||WideInt::from_name(&ty.name).is_some()));
                let inferred_left = wide::inferred_kind(right).map(|width| kind(width.name()));
                let hint = hint.or_else(|| wide::is_literal(left).then_some(inferred_left.as_ref()).flatten());
                let (ty, left) = self.fold_constant(left, hint)?;
                if (operator == "&&" && matches!(left, Expr::Boolean(false)))
                    || (operator == "||" && matches!(left, Expr::Boolean(true)))
                {
                    match self.fold_constant(right, Some(&ty)) {
                        Ok(_) => return Ok((kind("bool"), left)),
                        Err(e) if e.contains("division by zero")
                            || e.contains("remainder by zero")
                            || e.contains("arithmetic overflow")
                            || e.contains("shift") =>
                        {
                            return Ok((kind("bool"), left));
                        }
                        Err(e) => return Err(e),
                    }
                }
                let (_, right) = self.fold_constant(right, Some(&ty))?;
                Self::fold_constant_binary(operator, ty, left, right)?
            }
            Expr::Record { name, fields } if name == TUPLE_TYPE => {
                let types = expected.filter(|ty| ty.name == TUPLE_TYPE);
                let parts = fields.iter().enumerate().map(|(index, (field, value))|
                    self.fold_constant(value, types.and_then(|ty| ty.arguments.get(index)))
                    .map(|(ty, value)| (ty, (field.clone(), value)))).collect::<Result<Vec<_>,_>>()?;
                let (arguments, fields) = parts.into_iter().unzip();
                (Type { name: TUPLE_TYPE.into(), arguments }, Expr::Record { name: name.clone(), fields })
            }
            _ => return Err("const requires a compile-time expression".into()),
        }};
        if let Some(expected) = expected.filter(|expected| **expected != ty) {
            return Err(format!("constant has type {}, expected {}", ty.name, expected.name));
        }
        Ok((ty, value))
    }

    fn fold_constant_binary(operator: &str, ty: Type, left: Expr, right: Expr) -> Result<(Type, Expr), String> {
        let boolean = |value| Ok((kind("bool"), Expr::Boolean(value)));
        if let Some(width) = WideInt::from_name(&ty.name) {
            macro_rules! fold {
                ($lhs:ident, $rhs:ident, $variant:ident) => {{
                    if let Some(bits) = Bitwise::from_operator(operator) {
                        let value = bits.eval($lhs as u128, $rhs as u128, 128, width == WideInt::I128)
                            .ok_or("constant shift count must be in 0..128")?;
                        return Ok((ty, wide_expr(WideValue::$variant(value as _))));
                    }
                    let value = match operator {
                        "+" => $lhs.checked_add($rhs), "-" => $lhs.checked_sub($rhs), "*" => $lhs.checked_mul($rhs),
                        "/" => $lhs.checked_div($rhs), "%" => $lhs.checked_rem($rhs),
                        "==" => return boolean($lhs == $rhs), "!=" => return boolean($lhs != $rhs),
                        "<" => return boolean($lhs < $rhs), "<=" => return boolean($lhs <= $rhs),
                        ">" => return boolean($lhs > $rhs), ">=" => return boolean($lhs >= $rhs),
                        _ => return Err("operator is unavailable in a const expression".into()),
                    }.ok_or("constant arithmetic overflow or division by zero")?;
                    Ok((ty, wide_expr(WideValue::$variant(value))))
                }};
            }
            return match (wide::literal(width, &left), wide::literal(width, &right)) {
                (Some(WideValue::I128(lhs)), Some(WideValue::I128(rhs))) => fold!(lhs, rhs, I128),
                (Some(WideValue::U128(lhs)), Some(WideValue::U128(rhs))) => fold!(lhs, rhs, U128),
                _ => Err("constant operands do not fit their 128-bit type".into()),
            };
        }
        if let (Some(lhs), Some(rhs)) = (integer_literal(&left), integer_literal(&right)) {
            if let Some(operator) = Bitwise::from_operator(operator) {
                let width = NarrowInt::from_name(&ty.name).map_or(64, NarrowInt::bits);
                let signed = ty.name.starts_with('i');
                let bits = operator.eval(lhs as u128, rhs as u128, width, signed)
                    .ok_or_else(|| format!("constant shift count must be in 0..{width}"))?;
                let value = if signed { Bitwise::sign_extend(bits, width) } else { bits as i128 };
                let expr = integer_value(value, &ty)?;
                return Ok((ty, expr));
            }
            if operator == "%" && rhs == -1 && integer_value(-lhs, &ty).is_err() {
                return Err("constant arithmetic overflow".into());
            }
            let value = match operator {
                "+" => lhs.checked_add(rhs), "-" => lhs.checked_sub(rhs), "*" => lhs.checked_mul(rhs),
                "/" => lhs.checked_div(rhs), "%" => lhs.checked_rem(rhs),
                "==" => return boolean(lhs == rhs),
                "!=" => return boolean(lhs != rhs),
                "<" => return boolean(lhs < rhs),
                "<=" => return boolean(lhs <= rhs),
                ">" => return boolean(lhs > rhs),
                ">=" => return boolean(lhs >= rhs),
                _ => return Err("operator is unavailable in a const expression".into()),
            }.ok_or("constant arithmetic overflow or division by zero")?;
            let expr = integer_value(value, &ty)?;
            Ok((ty, expr))
        } else { match (left, right) {
            (Expr::Boolean(lhs), Expr::Boolean(rhs)) => match operator {
                "&&" => boolean(lhs && rhs), "||" => boolean(lhs || rhs),
                "==" => boolean(lhs == rhs), "!=" => boolean(lhs != rhs),
                _ => Err("operator is unavailable for bool constants".into()),
            },
            (Expr::Atom(lhs), Expr::Atom(rhs)) => match operator {
                "==" => boolean(lhs == rhs), "!=" => boolean(lhs != rhs),
                _ => Err("operator is unavailable for atom constants".into()),
            },
            (Expr::Char(lhs), Expr::Char(rhs)) => match operator {
                "==" => boolean(lhs == rhs), "!=" => boolean(lhs != rhs),
                "<" => boolean(lhs < rhs), "<=" => boolean(lhs <= rhs),
                ">" => boolean(lhs > rhs), ">=" => boolean(lhs >= rhs),
                _ => Err("operator is unavailable for char constants".into()),
            },
            _ => Err("const operator requires integer, bool, or atom operands".into()),
        }}
    }
}
