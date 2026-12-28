//! Verified retained bindings for one compiled Shell entry function.
//!
//! The entry's normal reply and its retained binding vector are independent.
//! Each binding has its own ValueShape; there is no aggregate layout over all
//! bindings, no extra source type, and no change to the ordinary/native ABI.
//! Source callers must perform HIR, effects and ownership validation before
//! lowering, including an explicit read of every binding at each successful
//! return. MIR verification proves types/SSA dominance, not source ownership.
use std::collections::{HashMap, HashSet};
use celc_parser::{Parameter, Program};
use super::{Block, Exit, Function, Op, Reg, Result, ValueShape};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnSite {
    pub block: Block,
    /// Register order matches Plan.bindings, independently of the reply.
    pub values: Vec<Reg>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub functions: Vec<Function>,
    pub entry: String,
    pub bindings: Vec<ValueShape>,
    pub returns: Vec<ReturnSite>,
}

/// Retain the final live SSA register of each named parameter/root local.
/// A name missing at any successful return rejects the entire plan. The
/// caller should not permit explicit early returns that bypass new bindings.
pub fn lower(program: &Program, entry: &str, bindings: &[Parameter]) -> Result<Plan> {
    lower_carried(program, entry, bindings)
}

/// Lower an internal boundary without imposing an artificial binding count.
pub fn lower_carried(program: &Program, entry: &str, bindings: &[Parameter]) -> Result<Plan> {
    let mut seen = HashSet::new();
    let mut names = Vec::with_capacity(bindings.len());
    let mut shapes = Vec::with_capacity(bindings.len());
    for binding in bindings {
        if !seen.insert(&binding.name) {
            return super::fail("duplicate session binding name");
        }
        names.push(binding.name.clone());
        shapes.push(super::shape(&binding.ty, &program.types)?);
    }
    let (functions, returns) = super::lower_profiles(program, &HashMap::new(), false, Some((entry, &names)))?;
    let plan = Plan { functions, entry: entry.into(), bindings: shapes, returns };
    verify(&plan)?;
    Ok(plan)
}

/// Validate an untrusted/mutated side table as well as the ordinary program.
/// This is separate from ordinary Function verification: a normal/native
/// consumer never sees or acts upon the retained-binding contract.
pub fn verify(plan: &Plan) -> Result<()> {
    if plan.functions.is_empty() {
        return super::fail("session program needs at least one function");
    }
    for shape in &plan.bindings {
        shape.layout().map_err(|error| super::Error(error.0))?;
    }
    let mut signatures = super::intrinsic_signatures();
    for function in &plan.functions {
        if function.recoverable || !function.captures.is_empty() || function.blocks.iter().any(|block|
            matches!(block.exit, Some(Exit::ReturnCaptured { .. }))) {
            return super::fail("session programs require ordinary, uncaptured functions");
        }
        if signatures.insert(function.name.clone(), function.signature.clone()).is_some() {
            return super::fail("duplicate or reserved session function");
        }
        if function.blocks.iter().flat_map(|block| &block.operations).any(|operation|
            matches!(operation, Op::Call { name, .. }|Op::CallUnit { name, .. } if name == &plan.entry)) {
            return super::fail("retained session entry cannot be called by a helper or itself");
        }
    }
    let entry = plan.functions.iter().find(|function| function.name == plan.entry)
        .ok_or_else(|| super::Error("session entry function is missing".into()))?;
    if entry.blocks.is_empty() || plan.returns.len() > entry.blocks.len() {
        return super::fail("invalid session return table size");
    }
    for function in &plan.functions { super::verify(function, &signatures)?; }
    let mut retained = vec![None; entry.blocks.len()];
    for site in &plan.returns {
        if site.values.len() != plan.bindings.len() {
            return super::fail("session return binding count mismatch");
        }
        let slot = retained.get_mut(site.block.0)
            .ok_or_else(|| super::Error("session return block out of bounds".into()))?;
        if slot.replace(&site.values).is_some() {
            return super::fail("duplicate session return block");
        }
        if !matches!(entry.blocks[site.block.0].exit, Some(Exit::Return(_)|Exit::ReturnUnit)) {
            return super::fail("session return table names a non-return block");
        }
    }

    // Reuse the SSA verifier's per-return type and dominance checks on a
    // private projection. The published entry stays ordinary; this clone is
    // never sent to an Actor, native backend, or runtime for execution.
    let mut projection = entry.clone();
    projection.recoverable = true;
    projection.captures = plan.bindings.clone();
    for (index, block) in projection.blocks.iter_mut().enumerate() {
        let reply = match block.exit.as_ref() {
            Some(Exit::Return(value)) => Some(*value),
            Some(Exit::ReturnUnit) => None,
            _ => continue,
        };
        let values = retained[index].ok_or_else(|| super::Error("session return is missing retained bindings".into()))?;
        block.exit = Some(Exit::ReturnCaptured { reply, values: values.clone() });
    }
    super::verify(&projection, &signatures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested::{BasicBlock, Signature};
    use crate::sum_layout::Value;
    use celc_parser::{Item, Type};

    fn parameter(name: &str, kind: &str) -> Parameter {
        Parameter { name: name.into(), ty: Type { name: kind.into(), arguments: Vec::new() } }
    }

    // A valid ordinary CFG whose final value is a join of two definitions.
    // The side table may retain the Phi, but neither branch-local operand
    // dominates the successful return on its own.
    fn joined_plan() -> Plan {
        Plan {
            entry: "entry".into(),
            bindings: vec![ValueShape::I64],
            returns: vec![ReturnSite { block: Block(3), values: vec![Reg(4)] }],
            functions: vec![Function {
                name: "entry".into(),
                file: None,
                locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
                signature: Signature { parameters: vec![ValueShape::Bool, ValueShape::I64], result: Some(ValueShape::I64) },
                parameters: vec![Reg(0), Reg(1)],
                kinds: vec![ValueShape::Bool, ValueShape::I64, ValueShape::I64, ValueShape::I64, ValueShape::I64],
                captures: Vec::new(), recoverable: false,
                blocks: vec![
                    BasicBlock { operations: Vec::new(), exit: Some(Exit::Branch { condition: Reg(0), yes: Block(1), no: Block(2) }), fault_target: None },
                    BasicBlock { operations: vec![Op::Const { dest: Reg(2), value: Value::I64(2) }], exit: Some(Exit::Jump(Block(3))), fault_target: None },
                    BasicBlock { operations: vec![Op::Const { dest: Reg(3), value: Value::I64(3) }], exit: Some(Exit::Jump(Block(3))), fault_target: None },
                    BasicBlock { operations: vec![Op::Phi { dest: Reg(4), sources: vec![(Block(1), Reg(2)), (Block(2), Reg(3))] }], exit: Some(Exit::Return(Reg(4))), fault_target: None },
                ],
            }],
        }
    }

    #[test]
    fn internal_boundaries_can_carry_arguments_beyond_the_shell_binding_limit() {
        let parameters = (0..65).map(|index| format!("value{index}:i64")).collect::<Vec<_>>().join(",");
        let ast = celc_parser::parse(&format!("entry({parameters}) -> {{}}.")).unwrap();
        let Item::Function(function) = &ast.items[0] else { panic!("expected entry"); };
        let plan = lower(&ast, "entry", &function.params).unwrap();
        assert_eq!(plan.bindings.len(), 65);
        verify(&plan).unwrap();
    }

    #[test]
    fn sixty_four_bindings_and_large_slice_have_no_combined_layout() {
        let mut parameters = vec!["slice:[i64]".to_owned()];
        parameters.extend((0..63).map(|index| format!("value{index}:i64")));
        let source = format!("entry({}):i64 -> value0.", parameters.join(","));
        let ast = celc_parser::parse(&source).unwrap();
        let Item::Function(function) = &ast.items[0] else { panic!("expected entry"); };
        let plan = lower(&ast, "entry", &function.params).unwrap();
        assert_eq!(plan.bindings.len(), 64);
        assert_eq!(plan.bindings[0].layout().unwrap().size, 8);
        assert_eq!(plan.functions[0].signature.result, Some(ValueShape::I64));
        assert!(plan.functions[0].captures.is_empty());
        assert!(!plan.functions[0].recoverable);
        assert!(plan.functions[0].blocks.iter().all(|block|
            !matches!(block.exit, Some(Exit::ReturnCaptured { .. }))));
        verify(&plan).unwrap();
        let mut too_many = plan;
        too_many.bindings.push(ValueShape::I64);
        assert!(verify(&too_many).is_err());
    }

    #[test]
    fn reply_and_multiple_retained_bindings_may_alias_one_register() {
        let ast = celc_parser::parse("entry():i64 -> first:i64=7, second:i64=first, first .").unwrap();
        let plan = lower(&ast, "entry", &[parameter("first", "i64"), parameter("second", "i64")]).unwrap();
        let site = &plan.returns[0];
        let Some(Exit::Return(reply)) = plan.functions[0].blocks[site.block.0].exit else { panic!("expected reply"); };
        assert_eq!(site.values, vec![reply, reply]);
        verify(&plan).unwrap();

        let ast = celc_parser::parse("entry(saved:i64) -> {}.").unwrap();
        let plan = lower(&ast, "entry", &[parameter("saved", "i64")]).unwrap();
        assert_eq!(plan.functions[0].signature.result, None);
        assert_eq!(plan.returns[0].values, vec![Reg(0)]);
        verify(&plan).unwrap();
    }

    #[test]
    fn rejects_incomplete_duplicated_and_misdirected_return_tables() {
        let valid = joined_plan();
        verify(&valid).unwrap();
        let mut missing = valid.clone();
        missing.returns.clear();
        assert!(verify(&missing).is_err());
        let mut duplicate = valid.clone();
        duplicate.returns.push(duplicate.returns[0].clone());
        assert!(verify(&duplicate).is_err());
        let mut outside = valid.clone();
        outside.returns[0].block = Block(outside.functions[0].blocks.len());
        assert!(verify(&outside).is_err());
        let mut not_return = valid;
        not_return.returns[0].block = Block(0);
        assert!(verify(&not_return).is_err());
    }

    #[test]
    fn rejects_capture_count_type_bounds_and_branch_dominance_mismatches() {
        let valid = joined_plan();
        verify(&valid).unwrap();
        let mut wrong_count = valid.clone();
        wrong_count.returns[0].values.clear();
        assert!(verify(&wrong_count).is_err());
        let mut wrong_type = valid.clone();
        wrong_type.bindings[0] = ValueShape::Bool;
        assert!(verify(&wrong_type).is_err());
        let mut out_of_bounds = valid.clone();
        out_of_bounds.returns[0].values[0] = Reg(99);
        assert!(verify(&out_of_bounds).is_err());
        let mut branch_local = valid;
        branch_local.returns[0].values[0] = Reg(2);
        // The executable CFG is still valid; only the retained binding is
        // invalid on the branch that defines Reg(3) instead of Reg(2).
        let function = &branch_local.functions[0];
        let signatures = HashMap::from([(function.name.clone(), function.signature.clone())]);
        super::super::verify(function, &signatures).unwrap();
        assert!(verify(&branch_local).is_err());
    }

    #[test]
    fn retained_entry_cannot_be_invoked_from_helpers_or_recursively() {
        let mut plan = joined_plan();
        plan.functions.push(Function {
            name: "helper".into(),
            file: None,
            locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
            signature: Signature { parameters: vec![ValueShape::Bool, ValueShape::I64], result: Some(ValueShape::I64) },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![ValueShape::Bool, ValueShape::I64, ValueShape::I64],
            captures: Vec::new(), recoverable: false,
            blocks: vec![BasicBlock {
                operations: vec![Op::Call { dest: Reg(2), name: "entry".into(), args: vec![Reg(0), Reg(1)] }],
                exit: Some(Exit::Return(Reg(2))), fault_target: None,
            }],
        });
        assert!(verify(&plan).is_err());
        let ast = celc_parser::parse("entry(value:i64):i64 -> entry(value) .").unwrap();
        assert!(lower(&ast, "entry", &[parameter("value", "i64")]).is_err());
    }
}
