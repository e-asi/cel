//! Shared exhaustive expression traversal for parser lowering passes.
//! Adding an AST variant must update this match instead of silently skipping
//! nested expressions in named calls, record defaults, or overload resolution.
use super::{ComprehensionOutput, Expr, Qualifier, Statement};

pub fn block(stmts: &mut [Statement], visit: &mut impl FnMut(&mut Expr)) {
    for stmt in stmts {
        match stmt {
            Statement::Let { value, .. } | Statement::Expr(value)
            | Statement::Return(Some(value)) => visit(value),
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(inner) => block(inner, visit),
            Statement::If { condition, then_body, else_body } => {
                visit(condition);
                block(then_body, visit);
                block(else_body, visit);
            }
            Statement::While { condition, body } => {
                visit(condition);
                block(body, visit);
            }
            Statement::For { iterable, body, .. } => {
                visit(iterable);
                block(body, visit);
            }
            Statement::Match { scrutinee, arms } => {
                visit(scrutinee);
                for arm in arms { block(&mut arm.body, visit); }
            }
        }
    }
}

pub fn children(expr: &mut Expr, visit: &mut impl FnMut(&mut Expr)) {
    match expr {
        Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::WideInteger(_)
        | Expr::Float(_) | Expr::Boolean(_) | Expr::String(_) | Expr::Atom(_)
        | Expr::Char(_) | Expr::Variable(_) => {}
        Expr::Case { scrutinee, arms } => {
            visit(scrutinee);
            for arm in arms { block(&mut arm.body, visit); }
        }
        Expr::Try(t) => {
            block(&mut t.body, visit);
            if let Some((_, e)) = &mut t.of_matcher { visit(e); }
            if let Some((_, _, e)) = &mut t.catch_matcher { visit(e); }
            block(&mut t.after_body, visit);
        }
        Expr::Typed { expression, .. } | Expr::Unary { operand: expression, .. }
        | Expr::Field { base: expression, .. } | Expr::Group(expression) => visit(expression),
        Expr::Binary { left, right, .. } => { visit(left); visit(right); }
        Expr::Call { callee, arguments } => {
            visit(callee);
            for arg in arguments { visit(arg); }
        }
        Expr::Record { fields, .. } => {
            for (_, value) in fields { visit(value); }
        }
        Expr::Array(items) | Expr::BinaryLiteral(items) => {
            for item in items { visit(item); }
        }
        Expr::MapLiteral(entries) => {
            for (key, value) in entries { visit(key); visit(value); }
        }
        Expr::Comprehension { output, qualifiers } => {
            match output {
                ComprehensionOutput::List(value) => visit(value),
                ComprehensionOutput::Map { key, value } => { visit(key); visit(value); }
                ComprehensionOutput::Binary(values) => {
                    for value in values { visit(value); }
                }
            }
            for qualifier in qualifiers {
                match qualifier {
                    Qualifier::Generate { iterable, .. }
                    | Qualifier::MapGenerate { iterable, .. }
                    | Qualifier::BinaryGenerate { iterable, .. } => visit(iterable),
                    Qualifier::Filter(condition) => visit(condition),
                }
            }
        }
        Expr::Index { base, index } => { visit(base); visit(index); }
        Expr::Slice { base, start, end } => {
            visit(base);
            if let Some(value) = start { visit(value); }
            if let Some(value) = end { visit(value); }
        }
    }
}

pub fn visit_block(stmts: &[Statement], visit: &mut impl FnMut(&Expr)) {
    for stmt in stmts {
        match stmt {
            Statement::Let { value, .. } | Statement::Expr(value)
            | Statement::Return(Some(value)) => visit(value),
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(inner) => visit_block(inner, visit),
            Statement::If { condition, then_body, else_body } => {
                visit(condition);
                visit_block(then_body, visit);
                visit_block(else_body, visit);
            }
            Statement::While { condition, body } => {
                visit(condition);
                visit_block(body, visit);
            }
            Statement::For { iterable, body, .. } => {
                visit(iterable);
                visit_block(body, visit);
            }
            Statement::Match { scrutinee, arms } => {
                visit(scrutinee);
                for arm in arms { visit_block(&arm.body, visit); }
            }
        }
    }
}

pub fn visit_children(expr: &Expr, visit: &mut impl FnMut(&Expr)) {
    match expr {
        Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::WideInteger(_)
        | Expr::Float(_) | Expr::Boolean(_) | Expr::String(_) | Expr::Atom(_)
        | Expr::Char(_) | Expr::Variable(_) => {}
        Expr::Case { scrutinee, arms } => {
            visit(scrutinee);
            for arm in arms { visit_block(&arm.body, visit); }
        }
        Expr::Try(t) => {
            visit_block(&t.body, visit);
            if let Some((_, e)) = &t.of_matcher { visit(e); }
            if let Some((_, _, e)) = &t.catch_matcher { visit(e); }
            visit_block(&t.after_body, visit);
        }
        Expr::Typed { expression, .. } | Expr::Unary { operand: expression, .. }
        | Expr::Field { base: expression, .. } | Expr::Group(expression) => visit(expression),
        Expr::Binary { left, right, .. } => { visit(left); visit(right); }
        Expr::Call { callee, arguments } => {
            visit(callee);
            for arg in arguments { visit(arg); }
        }
        Expr::Record { fields, .. } => {
            for (_, value) in fields { visit(value); }
        }
        Expr::Array(items) | Expr::BinaryLiteral(items) => {
            for item in items { visit(item); }
        }
        Expr::MapLiteral(entries) => {
            for (key, value) in entries { visit(key); visit(value); }
        }
        Expr::Comprehension { output, qualifiers } => {
            match output {
                ComprehensionOutput::List(value) => visit(value),
                ComprehensionOutput::Map { key, value } => { visit(key); visit(value); }
                ComprehensionOutput::Binary(values) => {
                    for value in values { visit(value); }
                }
            }
            for qualifier in qualifiers {
                match qualifier {
                    Qualifier::Generate { iterable, .. }
                    | Qualifier::MapGenerate { iterable, .. }
                    | Qualifier::BinaryGenerate { iterable, .. } => visit(iterable),
                    Qualifier::Filter(condition) => visit(condition),
                }
            }
        }
        Expr::Index { base, index } => { visit(base); visit(index); }
        Expr::Slice { base, start, end } => {
            visit(base);
            if let Some(value) = start { visit(value); }
            if let Some(value) = end { visit(value); }
        }
    }
}
