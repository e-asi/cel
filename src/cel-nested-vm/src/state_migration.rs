//! Bounded, pure state conversion shared by Shell and signed publication.
use std::collections::BTreeMap;
use cel_schema::Value as WireValue;
use celc_actor::nested_contract::{ActorTypeContract, encode_typed};
use celc_mir::{nested, sum_layout::{Value, ValueShape}};
use celc_parser::{CODE_CHANGE_STATE, Expr, Function, Item, Parameter, Program, Statement, StructDecl, Type, TypeDecl};
use crate::{Fault, eval, local_actor::ActorSourceSchema};

const ENTRY: &str = "__cel_shell_migrate";
const OLD: &str = "__cel_shell_migration_old";

fn invalid(message: impl Into<String>) -> Fault { Fault::InvalidPlan(message.into()) }

fn writes_old_state(body: &[Statement], old: &str) -> bool {
    fn root(expr: &Expr) -> &Expr {
        match expr {
            Expr::Field { base, .. } | Expr::Index { base, .. } | Expr::Group(base) => root(base),
            _ => expr,
        }
    }
    fn writes(expr: &Expr, old: &str) -> bool {
        let visit = |expr: &Expr| writes(expr, old);
        match expr {
            Expr::Binary { operator, left, right } =>
                matches!(operator.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=")
                    && matches!(root(left), Expr::Variable(name) if name == old)
                    || visit(left) || visit(right),
            Expr::Case { scrutinee, arms } => visit(scrutinee) || arms.iter().any(|arm| writes_old_state(&arm.body, old)),
            Expr::Try(t) => writes_old_state(&t.body, old)
                || t.of_matcher.as_ref().is_some_and(|(_, e)| visit(e))
                || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| visit(e))
                || writes_old_state(&t.after_body, old),
            Expr::Typed { expression, .. } | Expr::Unary { operand: expression, .. }
            | Expr::Field { base: expression, .. } | Expr::Group(expression) => visit(expression),
            Expr::Call { callee, arguments } => visit(callee) || arguments.iter().any(visit),
            Expr::Index { base, index } => visit(base) || visit(index),
            Expr::Slice { base, start, end } => visit(base) || start.iter().chain(end).any(|bound| visit(bound)),
            Expr::Array(values) => values.iter().any(visit),
            Expr::Record { fields, .. } => fields.iter().any(|(_, value)| visit(value)),
            _ => celc_parser::comprehension::children(expr).into_iter().any(visit),
        }
    }
    celc_parser::block_has_expression(body, &|expr| writes(expr, old))
}

fn plain(name: &str) -> Type { Type { name: name.into(), arguments: Vec::new() } }

fn actor_fields(program: &Program, name: &str, contract: &ActorTypeContract) -> Vec<Parameter> {
    let actor = program.items.iter().find_map(|item| match item {
        Item::Actor(actor) if actor.name == name => Some(actor), _ => None,
    }).expect("catalog Actor source");
    contract.state.iter().map(|field| {
        let source = actor.state.iter().find(|source| source.id == Some(field.id)).expect("catalog state source");
        Parameter { name: field.name.clone(), ty: source.ty.clone() }
    }).collect()
}

fn record(name: &str, fields: Vec<Parameter>) -> TypeDecl {
    TypeDecl::Struct(StructDecl { name: name.into(), fields, type_params: Vec::new(), type_bounds: Vec::new(),
        where_clause: Vec::new(), public: false })
}

fn declaration_name(declaration: &TypeDecl) -> &str {
    match declaration { TypeDecl::Struct(definition) => &definition.name, TypeDecl::Enum(definition) => &definition.name }
}

fn merge_old_types(old: &[TypeDecl], next: &mut Vec<TypeDecl>, fields: &mut [Parameter]) {
    let next_names = next.iter().map(declaration_name).collect::<std::collections::BTreeSet<_>>();
    let mut aliases = BTreeMap::new();
    for (index, declaration) in old.iter().enumerate() {
        let name = declaration_name(declaration);
        if next_names.contains(name) {
            let ty = plain(name);
            if ValueShape::parse_with_defs(&ty, old).ok() != ValueShape::parse_with_defs(&ty, next).ok() {
                aliases.insert(name, format!("{OLD}_type_{index}"));
            }
        }
    }

    fn rename(ty: &mut Type, aliases: &BTreeMap<&str, String>) {
        if let Some(alias) = aliases.get(ty.name.as_str()) { ty.name.clone_from(alias); }
        for argument in &mut ty.arguments { rename(argument, aliases); }
    }

    let mut additions = Vec::new();
    for declaration in old {
        let name = declaration_name(declaration);
        if next_names.contains(name) && !aliases.contains_key(name) { continue; }
        let mut declaration = declaration.clone();
        let target = aliases.get(name).map_or(name, String::as_str);
        match &mut declaration {
            TypeDecl::Struct(definition) => {
                definition.name = target.into();
                for field in &mut definition.fields { rename(&mut field.ty, &aliases); }
            }
            TypeDecl::Enum(definition) => {
                definition.name = target.into();
                for variant in &mut definition.variants {
                    if let Some(ty) = &mut variant.payload { rename(ty, &aliases); }
                }
            }
        }
        additions.push(declaration);
    }
    for field in fields { rename(&mut field.ty, &aliases); }
    next.extend(additions);
}

#[allow(clippy::large_enum_variant)]
pub(super) enum Migration { Additive, Explicit(eval::Program) }

impl Migration {
    pub(super) fn prepare(name: &str, old: &ActorTypeContract, new: &ActorTypeContract,
        previous: &ActorSourceSchema, next: &ActorSourceSchema) -> Result<Self, Fault> {
        Self::prepare_sources(name, old, new, &previous.program, &next.program, &next.upgrades)
    }

    pub(super) fn prepare_sources(name: &str, old: &ActorTypeContract, new: &ActorTypeContract,
        previous: &Program, source: &Program, upgrades: &[celc_parser::UpgradeDecl]) -> Result<Self, Fault> {
        let Some(upgrade) = upgrades.iter().find(|upgrade| upgrade.from == old.version) else {
            old.require_additive(new).map_err(|error| invalid(format!("Actor {name}: {}. Define code_change({}, old) to migrate changed fields", error.0, old.version)))?;
            return Ok(Self::Additive);
        };
        if upgrade.to != new.version {
            return Err(invalid(format!("Actor {name}: code_change targets version {}, but the release uses {}", upgrade.to, new.version)));
        }
        old.require_upgrade_handlers(new).map_err(|error| invalid(format!("Actor {name}: {}", error.0)))?;

        let mut types = source.types.clone();
        let mut old_fields = actor_fields(previous, name, old);
        merge_old_types(&previous.types, &mut types, &mut old_fields);
        types.push(record(OLD, old_fields));
        types.push(record(CODE_CHANGE_STATE, actor_fields(source, name, new)));
        if writes_old_state(&upgrade.body, &upgrade.old_parameter) {
            return Err(invalid("code_change old state is read-only"));
        }
        let entry = Function { name: ENTRY.into(), params: vec![Parameter {
            name: upgrade.old_parameter.clone(), ty: plain(OLD)
        }], output: Some(Type { name: "Result".into(), arguments: vec![plain(CODE_CHANGE_STATE), plain("String")] }),
        body: upgrade.body.clone(), type_params: Vec::new(), type_bounds: Vec::new(),
            where_clause: Vec::new(), is_async: false, public: false, message_id: None };
        let helpers = celc_mir::helpers::reachable(source, std::slice::from_ref(&entry))
            .map_err(|error| invalid(error.message))?;
        let mut items = helpers.into_iter().map(Item::Function).collect::<Vec<_>>();
        items.push(Item::Function(entry));
        let program = Program { aliases:Vec::new(),module: None, imports: Vec::new(), traits: Vec::new(), impls: Vec::new(), types, items, spans: Default::default() };
        let program = celc_mir::monomorphize::specialize(&program).map_err(|error| invalid(error.0))?;
        let functions = nested::lower(&program).map_err(|error| invalid(error.0))?;
        let effects=celc_mir::effect_summary::summarize(&functions);
        let entry_effects=effects.get(ENTRY).ok_or_else(||invalid("missing Actor migration effect summary"))?;
        if !entry_effects.deterministic_local(){
            // Preserve the established diagnostic for callers which test it.
            if entry_effects.contains(celc_mir::effect_summary::Effects::IO){
                return Err(invalid("Actor state migration cannot print or perform external I/O"));
            }
            return Err(invalid("Actor state migration cannot observe runtime state or call an unknown host operation"));
        }
        let program = eval::Program::new(functions).map_err(|error| invalid(error.to_string()))?;
        program.prepare_all(ENTRY).map_err(|error| invalid(error.to_string()))?;
        Ok(Self::Explicit(program))
    }

    pub(super) fn apply(&self, old: &ActorTypeContract, new: &ActorTypeContract,
        state: &WireValue, options: &mut eval::Options) -> Result<WireValue, Fault> {
        let Self::Explicit(program) = self else {
            return old.migrate_state(new, state).map_err(|error| invalid(error.0));
        };
        let decode = |contract: &ActorTypeContract, input: &WireValue| {
            contract.state.iter().map(|field| contract.read_state_field(input, field.id)
                .map_err(|error| invalid(error.0))).collect::<Result<Vec<_>, _>>()
        };
        let current = decode(old, state)?;
        let outcome = program.run(ENTRY, &[Value::Record(current)], options.clone());
        if let Some(error) = outcome.error { return Err(invalid(format!("Actor state migration failed: {error}"))); }
        let values = match outcome.reply {
            Some(Value::Ok(value)) => match *value {
                Value::Record(fields) => fields,
                _ => return Err(invalid("code_change must return Ok(State { ... })")),
            },
            Some(Value::Err(reason)) => return Err(invalid(format!("Actor code_change rejected migration: {}",
                match reason.as_ref() { Value::Text(message) => message.as_str(), _ => "invalid error value" }))),
            _ => return Err(invalid("code_change must return Result<State, String>")),
        };
        if values.len() != new.state.len() { return Err(invalid("Actor migration returned the wrong state field count")); }
        let mut fields = BTreeMap::new();
        for (field, value) in new.state.iter().zip(&values) {
            fields.insert(field.id, encode_typed(&field.shape, value).map_err(|error| invalid(error.0))?);
        }
        new.validate_state(&WireValue::Record(fields)).map_err(|error| invalid(error.0))
    }
}
