//! Serial sessions backed by typed values, never replayed source.
//! A submission executes against private input snapshots and publishes its
//! complete binding set only after validation and successful completion.
use std::collections::{BTreeMap, BTreeSet};
use std::borrow::Cow;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use celc_actor::local_actor::SHELL_ENTRY_FUNCTION as ENTRY;
use celc_parser::{Actor, Expr, Function, Item, MacroDefinitions, Parameter, Program, ReplySelectors, SourceContext, Statement, TypeAlias, TypeDecl};
use celc_mir::sum_layout::{Value, ValueShape};
use crate::{Diagnostic, Execution, Options, Result, MAX_SOURCE_BYTES};

const PREFIX: &str = "__cel_shell_";
const RESULT: &str = "__cel_shell_result";
const OBSERVER_SLOTS: usize = 128;
const OBSERVER_DEFINITION_BYTES: usize = 32 * 1024;
#[path="shell_callables.rs"]mod callables;
#[path="shell_completion.rs"]mod completion;
pub(crate) use completion::completion_start;
#[path="shell_actors.rs"] mod actors;

#[derive(Clone, Debug)]
pub struct Config {
    pub options: Options,
    pub request_timeout: Duration,
    /// Validate a transcript with symbolic bindings; never execute its MIR.
    pub check_only: bool,
    /// Primary module source root for automatic discovery and explicit loading.
    pub module_root: PathBuf,
    pub code_path: celc_project::code_path::CodePath,
    pub schedulers: usize,
    pub max_actors: usize,
    pub io: Option<cel_nested_vm::std_io::Config>,
    pub allow_node: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self { options: Options::default(), request_timeout: Duration::from_secs(30), check_only: false, code_path:Default::default(), module_root: ".".into(), schedulers: crate::default_schedulers(), max_actors: 1_048_576, io: Some(cel_nested_vm::std_io::Config::default()), allow_node: false }
    }
}
struct Binding { parameter: Parameter, shape: ValueShape }
enum Definition { Function(Function), Actor(Actor), Type(TypeDecl), Alias(TypeAlias),Trait(celc_parser::TraitDecl),Impl(celc_parser::ImplDecl) }
struct StoredDefinition { declaration: Definition, source: String }
impl StoredDefinition {
    fn append_to(&self, program: &mut Program) {
        match &self.declaration {
            Definition::Function(function) => program.items.push(Item::Function(function.clone())),
            Definition::Actor(actor) => program.items.push(Item::Actor(actor.clone())),
            Definition::Type(declaration) => program.types.push(declaration.clone()),
            Definition::Alias(declaration) => program.aliases.push(declaration.clone()),
            Definition::Trait(declaration) => program.traits.push(declaration.clone()),
            Definition::Impl(declaration) => program.impls.push(declaration.clone()),
        }
    }
}
pub struct Session {
    pure_observer: bool,
    code_names: std::sync::Arc<std::sync::RwLock<std::sync::Arc<[String]>>>,
    config: Config,
    bindings: Vec<Binding>,
    values: Vec<Value>,
    definitions: BTreeMap<String, StoredDefinition>,
    macros: MacroDefinitions,
    stored_bytes: usize,
    modules: Option<celc_project::shell::Snapshot>,
    callables: celc_async_mir::callables::Registry,
    shared:celc_async_mir::shared::Registry,
    shared_backend:Option<cel_nested_vm::shared_session::Backend>,
    actor_runtime: Option<actors::Runtime>,
    reply_selectors: ReplySelectors,
}
struct Candidate {
    program: Program,
    registry: celc_async_mir::callables::Registry,
    shared: celc_async_mir::shared::Registry,
    backend: Option<cel_nested_vm::shared_session::Compilation>,
    actors: Option<celc_actor::local_actor::Prepared>,
}
impl Candidate{fn effects(&self)->BTreeMap<String,cel_nested_vm::async_session::EffectSignature>{self.backend.as_ref().map(|b|b.signatures.clone()).unwrap_or_default()}}
fn error<T>(code: &str, message: impl Into<String>) -> Result<T> {
    Err(vec![Diagnostic::new("shell", code, message)])
}
fn entry(parameters: Vec<Parameter>, body: Vec<Statement>) -> Function {
    Function { name: ENTRY.into(), type_params: Vec::new(), type_bounds: Vec::new(),where_clause:vec![],
        is_async: false, public: false, message_id: None, params: parameters, output: None, body }
}
fn empty_program() -> Program {
    Program {traits:Vec::new(),impls:Vec::new(), module: None, imports: Vec::new(), types: Vec::new(), aliases: Vec::new(), items: Vec::new(), spans: Default::default() }
}
fn type_name(declaration: &TypeDecl) -> &str {
    match declaration { TypeDecl::Struct(value) => &value.name, TypeDecl::Enum(value) => &value.name }
}
fn clone_expr(value: Expr) -> Expr {
    Expr::Call { callee: Box::new(Expr::Variable("clone".into())), arguments: vec![value] }
}
fn shell_tokens<'a>(source: &str, raw: &'a [celc_lexer::Token], macros: &MacroDefinitions) -> Result<Cow<'a, [celc_lexer::Token]>> {
    let tokens = crate::checked_conditionals(source, raw, macros)?;
    if tokens.iter().any(|token| matches!(&token.kind, celc_lexer::Kind::Ident(name) if name.starts_with("__cel_"))) {
        return error("E_RESERVED", "__cel_ identifiers are reserved for the compiler");
    }
    Ok(tokens)
}
fn is_declaration(tokens: &[celc_lexer::Token]) -> bool {
    if matches!(tokens.first().map(|t|&t.kind),Some(celc_lexer::Kind::Ident(n))if n=="fn")&&matches!(tokens.get(1).map(|t|&t.kind),Some(celc_lexer::Kind::Symbol("("|"["))){return false;}
    use celc_lexer::{Kind, Token};
    if celc_parser::starts_definition(tokens) { return true; }
    if celc_parser::starts_type_alias(tokens) { return true; }
    if let [Token { kind: Kind::Ident(_), .. }, Token { kind: Kind::Symbol("(" | "<"), .. }, ..] = tokens {
        let mut depth = 0;
        for (index, token) in tokens.iter().enumerate().skip(1) {
            match token.kind {
                Kind::Symbol("(") => depth += 1,
                Kind::Symbol(")") if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        let typed_signature = tokens[index + 1].kind == Kind::Symbol(":") &&
                            tokens[index + 2..].iter()
                                .take_while(|token| !matches!(token.kind, Kind::Symbol("=" | ">=")))
                                .any(|token| token.kind == Kind::Symbol("->"));
                        if typed_signature || matches!(tokens[index + 1].kind, Kind::Symbol("->" | "{") | Kind::Keyword("begin"))
                            || matches!(&tokens[index + 1].kind, Kind::Ident(name) if name == "where")
                        {
                            return true;
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    tokens.first().is_some_and(|token| token.kind==Kind::Keyword("const") || matches!(&token.kind,
        celc_lexer::Kind::Ident(name) if matches!(name.as_str(), "fn"|"pub"|"struct"|"enum"|"trait"|"impl"|"actor"|"async"|"module"|"import")))
}
fn active_source<'a>(source: &'a str, tokens: Cow<'_, [celc_lexer::Token]>) -> Cow<'a, str> {
    let Cow::Owned(tokens) = tokens else { return Cow::Borrowed(source) };
    // Keep token spellings and byte/line positions for macros and diagnostics.
    let mut active = source.as_bytes().to_vec();
    let mut previous_end = 0;
    for token in tokens {
        for byte in &mut active[previous_end..token.span.start] {
            if !matches!(*byte, b'\n' | b'\r') { *byte = b' '; }
        }
        previous_end = token.span.end;
    }
    Cow::Owned(String::from_utf8(active).expect("masked source preserves complete UTF-8 tokens"))
}
fn ends_with_period(source: &str) -> bool {
    let Ok(tokens) = celc_lexer::tokenize(source) else { return false; };
    matches!(
        tokens.as_slice(),
        [.., celc_lexer::Token { kind: celc_lexer::Kind::Symbol("."), .. }, celc_lexer::Token { kind: celc_lexer::Kind::Eof, .. }]
    )
}
fn strip_declaration_period(source: &str) -> &str {
    let Ok(tokens) = celc_lexer::tokenize(source) else { return source; };
    if let [.., prev, dot, celc_lexer::Token { kind: celc_lexer::Kind::Eof, .. }] = tokens.as_slice() {
        if dot.kind == celc_lexer::Kind::Symbol(".") && matches!(prev.kind, celc_lexer::Kind::Symbol("}" | ";")) {
            return &source[..dot.span.start];
        }
    }
    source
}
fn parse(source: &str, original: &str, declarations: bool, existing: (&[Function], &[TypeAlias]), macros: &MacroDefinitions,
    parameters: Vec<Parameter>, selectors: &ReplySelectors) -> Result<(Program, MacroDefinitions, ReplySelectors)> {
    let (wrapped, offset) = if declarations {
        (source.to_owned(), 0)
    } else if ends_with_period(source) {
        let prefix = format!("{ENTRY}() ->\n");
        let len = prefix.len();
        (format!("{prefix}{source}"), len)
    } else {
        let prefix = format!("{ENTRY}() ->\n");
        let len = prefix.len();
        (format!("{prefix}{source}\n."), len)
    };
    let context = || SourceContext { file: "<shell>", synthetic_prefix_bytes: offset, snippet: !declarations };
    let entry = (!declarations).then_some((ENTRY, parameters));
    let parsed = celc_parser::parse_shell_source(&wrapped, context(), existing.0, macros, entry, selectors, existing.1);
    // A brace may close a returned record or the declaration itself. Let the
    // parser consume a function's period before treating it as a Shell delimiter.
    let parsed = parsed.or_else(|errors| {
        if declarations {
            let body = strip_declaration_period(source);
            if body.len() < source.len() && errors.first().is_some_and(|e| e.span.start == body.len()) {
                return celc_parser::parse_shell_source(body, context(), existing.0, macros, None, selectors, existing.1);
            }
        }
        Err(errors)
    });
    parsed.map_err(|errors| errors.into_iter().map(|error| {
        Diagnostic::source("parse", "E_PARSE", error.message, original,
            error.span.start.saturating_sub(offset)..error.span.end.saturating_sub(offset))
    }).collect())
}
fn has_async(program: &Program) -> bool {
    program.items.iter().any(|item| matches!(item, Item::Function(function) if function.is_async))
}
/// Checked on the linked graph (and again after callable lowering), before installing
/// definitions or creating any managed, shared, native-extension or host backend.
fn check_observer_functions(program: &Program) -> Result<()> {
    fn permitted(expr: &Expr) -> bool {
        if let Expr::Variable(name) = expr {
            if celc_parser::runtime_primitives::source_effect(name).is_some()
                || cel_nested_vm::nif::parse_nif_callee(name).is_some()
                || matches!(name.as_str(), "eval" | "apply" | "await" | "nif_call")
            { return false; }
            if name.starts_with("std::") {
                let pure = name.starts_with("std::text::") || name.starts_with("std::unicode::")
                    || name.starts_with("std::math::") || name == "std::binary::concat_parts";
                if !pure || celc_parser::value_builtins::ValueBuiltin::from_name(name).is_none() { return false; }
            }
        }
        let mut ok = true;
        celc_parser::ast_walk::visit_children(expr, &mut |child| ok &= permitted(child));
        ok
    }
    for item in &program.items {
        let Item::Function(f) = item else { return error("E_SHELL_PROFILE", "Actors are unavailable in the Observer shell"); };
        let mut ok = !f.is_async;
        celc_parser::ast_walk::visit_block(&f.body, &mut |expr| ok &= permitted(expr));
        if !ok { return error("E_SHELL_PROFILE", "Observer accepts pure synchronous Cel only"); }
    }
    Ok(())
}
fn specialize(program: &Program) -> Result<Program> {
    if !program.items.iter().any(|i|matches!(i,Item::Function(f)if !f.type_params.is_empty())){return Ok(program.clone());}
    celc_mir::monomorphize::specialize(program)
        .map_err(|error| vec![Diagnostic::new("specialize", "E_SPECIALIZE", error.0)])
}
fn async_entry(program: &mut Program) {
    if let Some(Item::Function(function)) = program.items.iter_mut().find(|item|
        matches!(item, Item::Function(function) if function.name == ENTRY)) {
        function.is_async = true;
    }
}
fn check_observer_mir(functions: &[celc_mir::nested::Function]) -> Result<()> {
    use celc_mir::nested::Op;
    for op in functions.iter().flat_map(|f| &f.blocks).flat_map(|block| &block.operations) {
        if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
            if cel_nested_vm::nif::parse_nif_callee(name).is_some()
                || celc_parser::runtime_primitives::source_effect(name).is_some() {
                return error("E_SHELL_PROFILE", "Host calls are unavailable in the Observer shell");
            }
        }
    }
    Ok(())
}
fn verified(candidate: &Candidate, allow_io: bool, allow_node: bool, pure_observer: bool) -> Result<Option<crate::asynchronous::Prepared>> {
    let program = &candidate.program;
    if let Some(actors) = &candidate.actors {
        let function = program.items.iter().find_map(|item| match item {
            Item::Function(function) if function.name == ENTRY => Some(function), _ => None,
        }).expect("Shell verification entry");
        return crate::asynchronous::prepare_shell(actors, program.clone(), function, allow_io, allow_node).map(Some);
    }
    if has_async(program) {
        let mut program = specialize(program)?;
        async_entry(&mut program);
        verified_async_session(program, &[],candidate.effects())?;
        return Ok(None);
    }
    crate::check_specialized(program)?;
    let functions = celc_mir::nested::lower(program)
        .map_err(|error| vec![Diagnostic::new("lower", "E_MIR", error.0)])?;
    if pure_observer { check_observer_mir(&functions)?; }
    let program = cel_nested_vm::eval::Program::new(functions)
        .map_err(|error| vec![Diagnostic::new("verify", error.code(), error.to_string())])?;
    program.prepare_resumable_one_shot(ENTRY)
        .map_err(|error| vec![Diagnostic::new("jit", error.code(), error.to_string())])?;
    Ok(None)
}
#[allow(clippy::large_enum_variant)]
enum SessionProgram {
    Synchronous(cel_nested_vm::eval::SessionProgram),
    Asynchronous(cel_nested_vm::async_session::Program),
    Managed { prepared: Box<crate::asynchronous::Prepared>, packed: bool, has_output: bool },
}
impl SessionProgram {
    #[allow(clippy::too_many_arguments)]
    fn run(self, parameters: Vec<Value>, options: Options,backend:Option<&mut cel_nested_vm::shared_session::Backend>,
        runtime: &mut Option<actors::Runtime>,schedulers:usize,max_actors:usize,io:Option<cel_nested_vm::std_io::Config>,attach:impl FnOnce(&cel_nested_vm::scheduled_actor::Service)->crate::observer::Registration) -> Result<cel_nested_vm::eval::SessionOutcome> {
        Ok(match self {
            Self::Synchronous(program) => program.run(&parameters, options),
            Self::Asynchronous(program) => program.run_with_effects(&parameters, options,backend.map(|b|b as &mut dyn cel_nested_vm::async_session::Effects)),
            Self::Managed { prepared, packed, has_output } => {
                let mut outcome = actors::Runtime::run(runtime, &prepared, parameters, options,schedulers,max_actors,io,attach)?;
                let mut bindings = Vec::new();
                if packed && outcome.error.is_none() {
                    let Some(Value::Record(values)) = outcome.reply.take() else {
                        return error("E_SHELL_STATE", "managed Shell returned an invalid binding record");
                    };
                    let mut values = values.into_iter();
                    if has_output { outcome.reply = values.next(); }
                    bindings = values.collect();
                }
                cel_nested_vm::eval::SessionOutcome { outcome, bindings }
            }
        })
    }
}
fn managed_session(mut program: Program, actors: &celc_actor::local_actor::Prepared, captures: &[Parameter], allow_io: bool, allow_node: bool) -> Result<SessionProgram> {
    let index = program.items.iter().position(|item| matches!(item, Item::Function(f) if f.name == ENTRY))
        .expect("managed Shell entry");
    let Item::Function(mut entry) = program.items.remove(index) else { unreachable!() };
    let has_output = entry.output.is_some();
    let packed = !captures.is_empty();
    if packed {
        let name = format!("{PREFIX}return_packet");
        let mut fields = Vec::new();
        if let Some(ty) = entry.output.take() { fields.push(Parameter { name: RESULT.into(), ty }); }
        fields.extend_from_slice(captures);
        let values = fields.iter().map(|p| (p.name.clone(), Expr::Variable(p.name.clone()))).collect();
        entry.body.pop();
        entry.body.push(Statement::Return(Some(Expr::Record { name: name.clone(), fields: values })));
        entry.output = Some(celc_parser::Type { name: name.clone(), arguments: Vec::new() });
        program.types.push(TypeDecl::Struct(celc_parser::StructDecl {
            name, public: false, type_params: Vec::new(), type_bounds: Vec::new(), where_clause: Vec::new(), fields,
        }));
    }
    let prepared = crate::asynchronous::prepare_shell(actors, program, &entry, allow_io, allow_node)?;
    Ok(SessionProgram::Managed { prepared: Box::new(prepared), packed, has_output })
}
fn verified_async_session(program: Program, bindings: &[Parameter],effects:BTreeMap<String,cel_nested_vm::async_session::EffectSignature>) -> Result<cel_nested_vm::async_session::Program> {
    let plan = celc_async_mir::session::lower(&program, ENTRY, bindings)
        .map_err(|error| vec![Diagnostic::new("lower", "E_SHELL_ASYNC", error.0)])?;
    cel_nested_vm::async_session::Program::new_with_effects(plan,effects)
        .map_err(|error| vec![Diagnostic::new("verify", error.code(), error.to_string())])
}
fn verified_session(program: Program, bindings: &[Parameter],effects:BTreeMap<String,cel_nested_vm::async_session::EffectSignature>, pure_observer: bool) -> Result<SessionProgram> {
    if has_async(&program) {
        return verified_async_session(program, bindings,effects).map(SessionProgram::Asynchronous);
    }
    // submit already specialized before inferring the tail and retained types.
    crate::check_specialized(&program)?;
    let plan = celc_mir::nested::session::lower(&program, ENTRY, bindings)
        .map_err(|error| vec![Diagnostic::new("lower", "E_MIR", error.0)])?;
    if pure_observer { check_observer_mir(&plan.functions)?; }
    cel_nested_vm::eval::SessionProgram::new(plan)
        .map(SessionProgram::Synchronous)
        .map_err(|error| vec![Diagnostic::new("verify", error.code(), error.to_string())])
}

impl Session {
    pub fn new(config: Config) -> Result<Self> {
        if config.options.deadline.is_some() || config.request_timeout.is_zero() ||
            Instant::now().checked_add(config.request_timeout).is_none() {
            return error("E_ARGUMENTS", "Shell requires a positive per-submission timeout, not an absolute deadline");
        }
        if config.options.max_depth == 0 || config.options.max_memory_bytes == 0 || config.options.max_output_bytes == 0 {
            return error("E_ARGUMENTS", "Shell budgets must be positive");
        }
        Ok(Self { pure_observer:false, code_names:Default::default(), config, bindings: Vec::new(), values: Vec::new(), definitions: BTreeMap::new(), macros: MacroDefinitions::default(), stored_bytes: 0, modules: None, callables:Default::default(),shared:Default::default(),shared_backend:None,actor_runtime:None,reply_selectors:ReplySelectors::new() })
    }
    pub(crate) fn pure_observer(config: Config) -> Result<Self> {
        let mut session = Self::new(config)?;
        session.pure_observer = true;
        Ok(session)
    }
    pub fn check_only(&self) -> bool { self.config.check_only }
    pub fn set_cancel_flag(&mut self, cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) {
        self.config.options.cancel = cancel;
    }
    pub fn observer_handle(&self) -> Option<cel_nested_vm::scheduled_actor::observer::Handle> {
        self.actor_runtime.as_ref().map(|rt| rt.observer_handle())
    }
    pub(crate) fn conditional_tokens<'a>(&self, tokens: &'a [celc_lexer::Token]) -> std::result::Result<Cow<'a, [celc_lexer::Token]>, celc_parser::ConditionalError> {
        celc_parser::select_conditionals(tokens, &self.macros, 0)
    }
    /// Metadata only: values are not formatted, cloned, or exposed here.
    pub fn bindings(&self) -> Vec<(&str, &ValueShape)> {
        self.bindings.iter().map(|binding| (binding.parameter.name.as_str(), &binding.shape)).collect()
    }
    pub fn definitions(&self) -> Vec<&str> {
        let mut names = self.definitions.keys().filter(|n|!n.starts_with("fn __cel_lambda_"))
            .map(String::as_str).chain(self.macros.names()).collect::<Vec<_>>();
        names.sort_unstable();
        names
    }
    pub(crate) fn has_user_name(&self, name: &str) -> bool {
        self.definitions.contains_key(&format!("fn {name}")) ||
            self.bindings.iter().any(|binding| binding.parameter.name == name) ||
            self.modules.as_ref().is_some_and(|modules| modules.has_imported_function(name))
    }
    pub fn modules(&self) -> Vec<&str> { self.modules.as_ref().map_or_else(Vec::new, |modules| modules.modules()) }
    pub fn module_imports(&self) -> &[String] { self.modules.as_ref().map_or(&[], |modules| modules.imports()) }
    /// Source-facing type names for reports. Stored types keep their canonical
    /// nominal identity and are never rewritten from this display projection.
    pub fn display_shape(&self, shape: &ValueShape) -> ValueShape {
        self.display_shape_with(shape,&self.callables,&self.shared)
    }
    fn display_shape_with(&self,shape:&ValueShape,registry:&celc_async_mir::callables::Registry,shared:&celc_async_mir::shared::Registry)->ValueShape{
        let type_name = |name: &str| registry.display_name(name).or_else(||shared.display_name(name)).or_else(||self.modules.as_ref().and_then(|modules| modules.display_type(name))).unwrap_or_else(|| name.into());
        fn show_type(ty: &celc_parser::Type, name: &impl Fn(&str) -> String) -> String {
            let owner = name(&ty.name);
            if ty.arguments.is_empty() { return owner; }
            let arguments = ty.arguments.iter().map(|ty| show_type(ty, name)).collect::<Vec<_>>();
            format!("{owner}<{}>", arguments.join(", "))
        }
        let display = |name: &str| match celc_actor::local_actor::reference_info(name) {
            Some((_, actor)) if !actor.is_empty() => {
                let ty = registry.restore(&celc_parser::Type { name: actor.into(), arguments: Vec::new() });
                format!("{}{}", &name[..name.len() - actor.len()], show_type(&ty, &type_name))
            }
            _ => type_name(name),
        };
        match shape {
            ValueShape::Array(child, count) => ValueShape::Array(Box::new(self.display_shape_with(child,registry,shared)), *count),
            ValueShape::Slice(child) => ValueShape::Slice(Box::new(self.display_shape_with(child,registry,shared))),
            ValueShape::Vector(child) => ValueShape::Vector(Box::new(self.display_shape_with(child,registry,shared))),
            ValueShape::Map(child) => ValueShape::Map(Box::new(self.display_shape_with(child,registry,shared))),
            ValueShape::Option(child) => ValueShape::Option(Box::new(self.display_shape_with(child,registry,shared))),
            ValueShape::Result(ok, error) => ValueShape::Result(Box::new(self.display_shape_with(ok,registry,shared)), Box::new(self.display_shape_with(error,registry,shared))),
            ValueShape::Struct { name, fields } => ValueShape::Struct { name: display(name), fields: fields.iter()
                .map(|(name, child)| (name.clone(), self.display_shape_with(child,registry,shared))).collect() },
            ValueShape::Enum { name, variants } => ValueShape::Enum { name: display(name), variants: variants.iter()
                .map(|(name, child)| (name.clone(), child.as_ref().map(|child| self.display_shape_with(child,registry,shared)))).collect() },
            _ => shape.clone(),
        }
    }
    pub fn reset(&mut self) { self.actor_runtime=None;self.code_names=Default::default();self.reply_selectors.clear();self.shared_backend=None;self.shared=Default::default();self.bindings.clear(); self.values.clear(); self.definitions.clear(); self.macros = MacroDefinitions::default(); self.stored_bytes = 0; self.modules = None; self.callables=Default::default(); }
    pub fn shared_stats(&self)->cel_nested_vm::shared_session::ResourceStats{self.shared_backend.as_ref().map(|b|b.stats()).unwrap_or_default()}
    fn collect_shared(&mut self)->Result<()>{
        if let Some(runtime)=self.actor_runtime.as_mut(){runtime.publish_bindings(self.bindings.iter().zip(&self.values).map(|(b,v)|(&b.shape,v)));}
        if let Some(backend)=self.shared_backend.as_mut(){backend.collect(self.bindings.iter().zip(&self.values).map(|(b,v)|(&b.shape,v))).map_err(|e|vec![Diagnostic::new("shell",e.code(),e.to_string())])?;}
        Ok(())
    }
    fn retain_callables(&mut self,mut registry:celc_async_mir::callables::Registry){
        let resources=self.shared_backend.as_ref().map(|b|b.state_shapes()).unwrap_or_default();
        registry.retain_shapes(self.bindings.iter().map(|b|&b.shape).chain(resources.iter()),
            |name| celc_actor::local_actor::reference_info(name).map(|(_, actor)| actor).filter(|actor| !actor.is_empty()),
            self.actor_runtime.as_ref().map_or_else(Vec::new, actors::Runtime::actor_types));
        self.callables=registry;
        self.shared.retain_shapes(self.bindings.iter().map(|b|&b.shape).chain(resources.iter()));
    }
    /// Load an additional direct module import, or replace an existing one.
    /// The whole selected source graph is read and checked as one candidate;
    /// successful publication never executes a module's main or any initializer.
    pub fn load_module(&mut self, module: &str) -> Result<Execution> {
        let mut imports = self.module_imports().to_vec();
        let is_new = !imports.iter().any(|name| name == module);
        if is_new { imports.push(module.into()); }
        self.replace_modules(&imports, is_new)
    }
    pub fn reload_modules(&mut self) -> Result<Execution> {
        let imports = self.module_imports().to_vec();
        if imports.is_empty() { return error("E_SHELL_MODULES", "no modules loaded; use load(\"app.math\") first"); }
        self.replace_modules(&imports, false)
    }
    fn replace_modules(&mut self, imports: &[String], extend:bool) -> Result<Execution> {
        // Once a load succeeds, subsequent reloads use that canonical root.
        let root = self.modules.as_ref().map_or(self.config.module_root.as_path(), |modules| modules.root());
        let previous = if extend { self.modules.as_ref() } else { None };
        let candidate = if self.pure_observer {
            celc_project::shell::Snapshot::load_bundled(imports, previous)
        } else { celc_project::shell::Snapshot::load_on_path(root, &self.config.code_path, imports, &|source| {
            crate::source_tokens(source).and_then(|tokens| shell_tokens(source, &tokens, &MacroDefinitions::default()).map(|_| ()))
                .map_err(|diagnostics| diagnostics.into_iter()
                .map(|diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message)).collect::<Vec<_>>().join("\n"))
        }, previous) }.map_err(|error| vec![Diagnostic::new("link", "E_SHELL_MODULE", error.0)])?;
        let mut program = self.program();
        program.items.push(Item::Function(entry(self.bindings.iter().map(|b|b.parameter.clone()).collect(), Vec::new())));
        self.restore_parameters(&mut program);
        let program = candidate.link_shell_with_roots(&program, &mut ReplySelectors::new(), self.callables.targets())
            .map_err(|error| vec![Diagnostic::new("link", "E_SHELL_MODULE", error.0)])?;
        let prepared=self.prepare_candidate(program)?;let bindings=self.validate_bindings(&prepared.program)?;let values=self.remap_values(&bindings);
        self.verify_candidate(&prepared)?;self.shared=prepared.shared;self.publish_callables(prepared.registry,bindings,values);
        *self.code_names.write().unwrap_or_else(|e|e.into_inner())=candidate.modules().into_iter().map(str::to_owned).collect();
        self.modules = Some(candidate);
        Ok(Execution { outcome: crate::asynchronous::empty_outcome(), result_type: None, checked_only: true })
    }
    fn link(&self, mut program: Program, selectors: &mut ReplySelectors) -> Result<Program> {
        self.restore_parameters(&mut program);
        match &self.modules {
            Some(modules) => modules.link_shell_with_roots(&program, selectors, self.callables.targets())
                .map_err(|error| vec![Diagnostic::new("link", "E_SHELL_MODULE", error.0)]),
            None => {
                celc_parser::type_aliases::expand(&mut program, selectors)
                    .map_err(|error| vec![Diagnostic::new("type", "E_TYPE_ALIAS", error)])?;
                Ok(program)
            }
        }
    }
    fn verify_candidate(&self, candidate: &Candidate) -> Result<()> {
        let prepared = verified(candidate, self.config.io.is_some(), self.config.allow_node, self.pure_observer)?;
        if let (Some(runtime), Some(prepared)) = (&self.actor_runtime, prepared) {
            let deadline = Instant::now().checked_add(self.config.request_timeout).ok_or_else(|| vec![
                Diagnostic::new("shell", "E_ARGUMENTS", "per-submission timeout is too large")])?;
            runtime.install_catalog(&prepared, &self.config.options, deadline)?;
        }
        Ok(())
    }
    fn restore_parameters(&self,program:&mut Program){for item in &mut program.items{if let Item::Function(f)=item{for p in &mut f.params{p.ty=self.callables.restore(&self.shared.restore(&restore_actor_type(&p.ty)));}}}}
    fn prepare_candidate(&self,mut program:Program)->Result<Candidate>{
        if self.pure_observer {
            check_observer_functions(&program)?;
        }
        let actors = program.items.iter().filter_map(|item| match item { Item::Actor(actor) => Some(actor), _ => None });
        let has_actors = actors.clone().next().is_some();
        if has_actors {
            let mut names = program.types.iter().map(type_name).chain(program.traits.iter().map(|t| t.name.as_str()))
                .chain(program.items.iter().filter_map(|item| match item {
                    Item::Function(f) => Some(celc_parser::constant_name(&f.name).unwrap_or(&f.name)), _ => None,
                })).collect::<BTreeSet<_>>();
            for actor in actors {
                if !names.insert(&actor.name) {
                    return error("E_SHELL_DEFINITION", format!("duplicate Shell declaration {}", actor.name));
                }
            }
            // A generic Actor can outlive the last Shell variable holding its
            // handle. Keep its specialization in scope for later definitions.
            if let Some(runtime) = &self.actor_runtime {
                use celc_parser::Type;
                let parameters = runtime.actor_types().into_iter()
                    .map(|name| self.callables.restore(&Type { name, arguments: Vec::new() }))
                    .filter(|ty| !ty.arguments.is_empty() && program.items.iter().any(|item|
                        matches!(item, Item::Actor(actor) if actor.name == ty.name)))
                    .enumerate().map(|(index, ty)| Parameter {
                        name: format!("actor_{index}"), ty: Type { name: "ActorRef".into(), arguments: vec![ty] },
                    }).collect::<Vec<_>>();
                if !parameters.is_empty() {
                    let mut roots = entry(parameters, Vec::new());
                    roots.name = format!("{PREFIX}actor_type_roots");
                    program.items.push(Item::Function(roots));
                }
            }
        }
        celc_async_mir::shared::validate_source(&program).map_err(|e|vec![Diagnostic::new("type","E_SHELL_SHARED",e.0)])?;
        let mut prepared=celc_async_mir::callables::prepare_registered(&program,&self.callables).map_err(|e|vec![Diagnostic::new("type","E_SHELL_CALLABLE",e.0)])?;
        let managed = has_actors || celc_actor::local_actor::uses_select_tasks(&prepared.program)||celc_actor::local_actor::uses_shell_service(&prepared.program);
        if self.pure_observer && (managed || celc_async_mir::shared::needed(&prepared.program) || has_async(&prepared.program)) {
            return error("E_SHELL_PROFILE", "Observer accepts pure synchronous Cel only");
        }
        if managed || celc_async_mir::shared::needed(&prepared.program){
            let (mut program,mut shared)=celc_async_mir::shared::expand_registered(&prepared.program).map_err(|e|vec![Diagnostic::new("type","E_SHELL_SHARED",e.0)])?;
            if let Some(runtime)=&self.actor_runtime{runtime.align_member_ids(&mut program);}
            shared.merge(&self.shared);
            let code = if managed { "E_SHELL_ACTOR" } else { "E_SHELL_SHARED" };
            let local=if managed{celc_actor::local_actor::prepare_shell_session(&program)}else{celc_actor::local_actor::prepare_shared_session(&program)}
                .map_err(|e|vec![Diagnostic::new("type",code,e.0)])?;
            if managed {
                return Ok(Candidate { program: local.program().clone(), registry: prepared.registry,
                    shared, backend: None, actors: Some(local) });
            }
            let backend=cel_nested_vm::shared_session::Compilation::compile(&local).map_err(|e|vec![Diagnostic::new("shell",e.code(),e.to_string())])?;
            if let Some(current)=&self.shared_backend{current.validate(&backend).map_err(|e|vec![Diagnostic::new("shell","E_SHELL_TYPE_CHANGE",e.to_string())])?;}
            let mut program=local.program().clone();
            program.items.retain(|item|matches!(item,Item::Function(f)if !celc_async_mir::builtins::is_local_actor(&f.name)||celc_async_mir::shared::external(&f.name)));
            return Ok(Candidate{program,registry:prepared.registry,shared,backend:Some(backend),actors:None});
        }
        celc_actor::local_actor::infer_suspension(&mut prepared.program).map_err(|e|vec![Diagnostic::new("type","E_SHELL_EFFECT",e.0)])?;
        if self.pure_observer { check_observer_functions(&prepared.program)?; }
        Ok(Candidate{program:prepared.program,registry:prepared.registry,shared:self.shared.clone(),backend:None,actors:None})
    }
    fn validate_bindings(&self, program: &Program) -> Result<Vec<Binding>> {
        let mut result=vec![];
        for binding in &self.bindings {
            let shape=ValueShape::parse_with_defs(&binding.parameter.ty,&program.types).ok();
            if !shape.as_ref().is_some_and(|shape|callables::compatible(&binding.shape,shape)) {
                return error("E_SHELL_TYPE_CHANGE", format!("definition changes saved binding '{}' type; use drop(\"{}\") or reset() before replacing its type",
                    binding.parameter.name, binding.parameter.name));
            }
            result.push(Binding{parameter:binding.parameter.clone(),shape:shape.unwrap()});
        }
        Ok(result)
    }
    fn remap_values(&self,bindings:&[Binding])->Vec<Value>{
        self.values.iter().zip(self.bindings.iter().zip(bindings)).map(|(v,(a,b))|callables::remap(v,&a.shape,&b.shape)).collect()
    }
    fn publish_callables(&mut self,registry:celc_async_mir::callables::Registry,bindings:Vec<Binding>,values:Vec<Value>){
        self.bindings=bindings;self.values=values;self.retain_callables(registry);
    }
    fn prune_anonymous(&mut self){
        fn expr(e:&Expr,names:&mut Vec<String>){match e{
            Expr::Case{scrutinee,arms}=>{expr(scrutinee,names);for arm in arms{body(&arm.body,names);}},
            Expr::Try(t)=>{
                body(&t.body,names);
                if let Some((_,e))=&t.of_matcher{expr(e,names);}
                if let Some((_,_,e))=&t.catch_matcher{expr(e,names);}
                body(&t.after_body,names);
            }
            Expr::Variable(n)if celc_parser::is_anonymous_name(n)=>names.push(n.clone()),
            Expr::Call{callee,arguments}=>{expr(callee,names);for a in arguments{expr(a,names);}},
            Expr::Unary{operand,..}|Expr::Group(operand)|Expr::Field{base:operand,..}|Expr::Typed{expression:operand,..}=>expr(operand,names),
            Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>{expr(left,names);expr(right,names);},
            Expr::Record{fields,..}=>for(_,e)in fields{expr(e,names);},Expr::Array(v)=>for e in v{expr(e,names);},
            Expr::Slice{base,start,end}=>{expr(base,names);for e in start.iter().chain(end){expr(e,names);}},
            _=>for e in celc_parser::comprehension::children(e){expr(e,names);},
        }}
        fn body(b:&[celc_parser::Statement],names:&mut Vec<String>){use celc_parser::Statement as S;for s in b{match s{
            S::Let{value,..}|S::Expr(value)|S::Return(Some(value))=>expr(value,names),S::Block(b)=>body(b,names),
            S::For{iterable,body:b,..}=>{expr(iterable,names);body(b,names);},S::While{condition,body:b}=>{expr(condition,names);body(b,names);},
            S::If{condition,then_body,else_body}=>{expr(condition,names);body(then_body,names);body(else_body,names);},
            S::Match{scrutinee,arms}=>{expr(scrutinee,names);for a in arms{body(&a.body,names);}},_=>{},
        }}}
        let mut pending = self.callables.targets();
        for definition in self.definitions.values() {
            match &definition.declaration {
                Definition::Function(f) if !celc_parser::is_anonymous_name(&f.name) => body(&f.body, &mut pending),
                Definition::Actor(actor) => {
                    for field in &actor.state { expr(&field.initial, &mut pending); }
                    for handler in &actor.handlers { body(&handler.body, &mut pending); }
                    for upgrade in &actor.upgrades { body(&upgrade.body, &mut pending); }
                }
                Definition::Trait(t) => for m in &t.methods { body(&m.function.body, &mut pending); },
                Definition::Impl(i) => for m in &i.methods { body(&m.body, &mut pending); },
                _ => {}
            }
        }
        let mut live=BTreeSet::new();while let Some(n)=pending.pop(){if live.insert(n.clone()){if let Some(d)=self.definitions.get(&format!("fn {n}")){if let Definition::Function(f)=&d.declaration{body(&f.body,&mut pending);}}}}
        self.definitions.retain(|_,d|!matches!(&d.declaration,Definition::Function(f)if celc_parser::is_anonymous_name(&f.name)&&!live.contains(&f.name)));
    }
    pub fn drop_binding(&mut self, name: &str) -> bool {
        let Some(index) = self.bindings.iter().position(|binding| binding.parameter.name == name) else { return false; };
        self.bindings.remove(index);
        self.reply_selectors.remove(name);
        if !self.config.check_only { self.stored_bytes -= value_bytes(&self.values.remove(index)).expect("validated binding size"); }
        // All cell operations have settled before a submission returns.
        self.collect_shared().expect("validated Shared state");self.retain_callables(self.callables.clone());self.prune_anonymous();true
    }
    fn program(&self) -> Program {
        let mut program = empty_program();
        for definition in self.definitions.values() {
            definition.append_to(&mut program);
        }
        program
    }
    pub fn submit(&mut self, source: &str) -> Result<Execution> {
        self.submit_with_shape(source).map(|(execution, _)| execution)
    }

    // The text renderer needs the original nominal identities to read Heap
    // descriptors, alongside the display names returned in Execution.
    fn rewrite_dynamic_calls(&self, body: &mut [Statement]) -> bool {
        let mut atom_bindings: BTreeSet<String> = self
            .bindings
            .iter()
            .filter(|b| b.shape == ValueShape::Atom)
            .map(|b| b.parameter.name.clone())
            .collect();
        let mut shadowed: BTreeSet<String> = self
            .bindings
            .iter()
            .map(|b| b.parameter.name.clone())
            .collect();
        for def in self.definitions.values() {
            if let Definition::Function(f) = &def.declaration {
                shadowed.insert(celc_parser::call_lowering::base_name(&f.name).to_owned());
            }
        }
        if let Some(modules) = &self.modules {
            for name in ["eval", "apply"] {
                if modules.has_imported_function(name) {
                    shadowed.insert(name.to_owned());
                }
            }
        }
        let shapes: BTreeMap<String, ValueShape> = self
            .bindings
            .iter()
            .map(|b| (b.parameter.name.clone(), b.shape.clone()))
            .collect();
        let mut seq = 0usize;
        let mut used_term = false;
        rewrite_dyn_stmts(body, &mut atom_bindings, &shapes, &shadowed, &mut seq, &mut used_term);
        used_term
    }
    pub(crate) fn submit_with_shape(&mut self, source: &str) -> Result<(Execution, Option<ValueShape>)> {
        let raw_tokens = crate::source_tokens(source)?;
        if self.pure_observer && raw_tokens.windows(3).enumerate().any(|(i, head)| {
            use celc_lexer::Kind;
            (i == 0 || raw_tokens[i-1].kind == Kind::Symbol("."))
                && head[0].kind == Kind::Symbol("-") && head[0].span.end == head[1].span.start
                && matches!(&head[1].kind, Kind::Ident(n) if matches!(n.as_str(),"include"|"include_lib"|"define"|"ifdef"|"ifndef"|"undef"))
                && head[2].kind == Kind::Symbol("(")
        }) {
            return error("E_SHELL_PROFILE", "Observer does not accept preprocessor directives");
        }
        let tokens = shell_tokens(source, &raw_tokens, &self.macros)?;
        let declarations = is_declaration(&tokens);
        let selected = active_source(source, tokens);
        let constants:Vec<_>=self.definitions.values().filter_map(|definition|match &definition.declaration{
            Definition::Function(function) if celc_parser::constant_name(&function.name).is_some()=>Some(function.clone()),
            _=>None,
        }).collect();
        let parameters = self.bindings.iter().map(|binding| binding.parameter.clone()).collect();
        let aliases: Vec<_> = self.definitions.values().filter_map(|definition| match &definition.declaration {
            Definition::Alias(alias) if declarations => Some(alias.clone()),
            _ => None,
        }).collect();
        let (parsed, macros, mut selectors) = parse(&selected, source, declarations, (&constants, &aliases), &self.macros, parameters, &self.reply_selectors)?;
        if self.pure_observer && macros.source_bytes() != 0 {
            return error("E_SHELL_PROFILE", "Observer does not accept macro declarations");
        }
        if self.pure_observer && (!parsed.traits.is_empty() || !parsed.impls.is_empty()) {
            return error("E_SHELL_PROFILE", "Observer does not accept trait or impl declarations");
        }
        let source = selected.as_ref();
        let mut imports=self.module_imports().to_vec();
        let old_count=imports.len();
        let candidates=celc_project::code_path::referenced(&parsed);
        if candidates.iter().any(|c|!imports.iter().any(|name|name==c)){
            let dirs = if self.pure_observer { Vec::new() } else {
                self.config.code_path.directories(Some(&self.config.module_root)).map_err(|e|vec![Diagnostic::new("link","E_CODE_PATH",e.0)])?
            };
            for candidate in candidates {
                if imports.iter().any(|name|name==&candidate){continue;}
                let module=celc_project::code_path::resolve(&candidate,&dirs,false)
                    .map_err(|e|vec![Diagnostic::new("link","E_CODE_PATH",e.0)])?;
                if imports.iter().any(|name|name==module){continue;}
                if self.pure_observer && celc_project::code_path::bundled(module)
                    && !matches!(module, "std.lists" | "std.maps" | "std.math" | "std.string") {
                    return error("E_SHELL_PROFILE", "Observer supports the pure lists, maps, math and string modules");
                }
                if celc_project::code_path::bundled(module)||celc_project::code_path::which(&dirs,module)
                    .map_err(|e|vec![Diagnostic::new("link","E_CODE_PATH",e.0)])?.is_some(){
                    imports.push(module.to_owned());
                }
            }
        }
        if imports.len()!=old_count{self.replace_modules(&imports,true)?;}
        if declarations { return self.define(source, parsed, macros).map(|execution| (execution, None)); }
        let mut function=None;let mut pending_lambdas=BTreeMap::new();
        for item in parsed.items{match item{
            Item::Function(f)if f.name==ENTRY=>{if function.replace(f).is_some(){return error("E_SHELL_INPUT","duplicate Shell entry");}},
            Item::Function(f)if celc_parser::is_anonymous_name(&f.name)=>{let key=format!("fn {}",f.name);if let Some(old)=self.definitions.get(&key){if !matches!(&old.declaration,Definition::Function(old)if *old==f){return error("E_SHELL_DEFINITION","anonymous identity collision");}}else{pending_lambdas.insert(key,StoredDefinition{declaration:Definition::Function(f),source:source.into()});}},
            _=>return error("E_SHELL_INPUT","expected a Shell snippet"),
        }}
        let Some(mut function)=function else{return error("E_SHELL_INPUT","missing Shell entry");};
        if !parsed.types.is_empty() || !parsed.aliases.is_empty() || parsed.module.is_some() || !parsed.imports.is_empty() || function.name != ENTRY {
            return error("E_SHELL_INPUT", "submit declarations separately from statements");
        }
        if celc_parser::block_has_return(&function.body) {
            return error("E_SHELL_RETURN", "use a final expression in Shell snippets; return is allowed inside defined functions");
        }
        if !self.pure_observer && self.rewrite_dynamic_calls(&mut function.body) {
            let mut imports = self.module_imports().to_vec();
            if !imports.iter().any(|name| name == "std.term") {
                imports.push("std.term".to_owned());
                self.replace_modules(&imports, true)?;
            }
        }
        let source_bytes = self.definitions.values().map(|definition| definition.source.len()).sum::<usize>();
        if self.pure_observer && (self.definitions.len() + pending_lambdas.len() > OBSERVER_SLOTS
            || source_bytes + source.len() * pending_lambdas.len() > OBSERVER_DEFINITION_BYTES) {
            return error("E_SOURCE_LIMIT", "Observer shell definition budget reached");
        }
        if source_bytes.saturating_add(source.len()).saturating_add(self.macros.source_bytes()) > MAX_SOURCE_BYTES {
            return error("E_SOURCE_LIMIT", "active declarations and submission exceed source size limit");
        }
        let mut combined = self.definitions.values().map(|definition| definition.source.as_str()).collect::<Vec<_>>().join("\n");
        combined.push('\n'); combined.push_str(source);
        crate::check_source(&combined)?;
        function.is_async = function.body.iter().any(celc_async_mir::control::statement_await);
        let mut program = self.program();
        for definition in pending_lambdas.values(){if let Definition::Function(f)=&definition.declaration{program.items.push(Item::Function(f.clone()));}}
        program.items.push(Item::Function(function));
        let program = self.link(program, &mut selectors)?;
        let prepared=self.prepare_candidate(program)?;let incoming=self.validate_bindings(&prepared.program)?;let incoming_values=self.remap_values(&incoming);
        let effects=prepared.effects();let candidate_registry=prepared.registry;let mut program = specialize(&prepared.program)?;
        let managed = prepared.actors.is_some();
        let asynchronous = has_async(&program);
        let inference = if asynchronous {
            async_entry(&mut program);
            let typed = celc_async_mir::builtins::inject(&program)
                .map_err(|error| vec![Diagnostic::new("type", "E_BUILTIN", error.0)])?;
            celc_hir::infer_async_shell(&typed, ENTRY)
        } else { celc_hir::infer_shell(&program, ENTRY) };
        let (output, inferred_parameters) = inference
            .map_err(|errors| errors.into_iter().map(Diagnostic::from_hir).collect::<Vec<_>>())?;
        let output_shape = output.as_ref().map(|ty| ValueShape::parse_with_defs(ty, &program.types))
            .transpose().map_err(|error| vec![Diagnostic::new("type", "E_SHELL_TYPE", error.0)])?;
        if managed && (incoming.iter().any(|binding| shared_capability(&binding.shape))
            || output_shape.as_ref().is_some_and(shared_capability))
        {
            return error("E_SHELL_ACTOR_SCOPE", "Shared values cannot be transferred between Shell execution backends");
        }
        let displayed_output=output_shape.as_ref().map(|s|self.display_shape_with(s,&candidate_registry,&prepared.shared));
        let mut parameters = Vec::new();
        let mut shapes = Vec::new();
        for parameter in inferred_parameters.iter().filter(|parameter|
            !parameter.name.starts_with(celc_parser::TUPLE_BINDING_PREFIX)
                && !parameter.name.starts_with(celc_parser::list_patterns::PREFIX))
        {
            let shape = ValueShape::parse_with_defs(&parameter.ty, &program.types)
                .map_err(|error| vec![Diagnostic::new("type", "E_SHELL_TYPE", error.0)])?;
            if managed && shared_capability(&shape) { continue; }
            parameters.push(parameter.clone());
            shapes.push(shape);
        }
        if self.pure_observer && parameters.len() > OBSERVER_SLOTS {
            return error("E_SHELL_LIMIT", "Observer shell binding budget reached");
        }
        selectors.retain(|name, _| parameters.iter().any(|p| p.name == *name && p.ty.name == celc_actor::local_actor::REF_TYPE));
        let function = program.items.iter_mut().find_map(|item| match item {
            Item::Function(function) if function.name == ENTRY => Some(function), _ => None,
        }).expect("specialized entry");
        if asynchronous {
            // Segments need exact types for values crossing an await. Infer
            // user root lets first, then write those types into the owned AST.
            for statement in &mut function.body {
                if let Statement::Let { name, ty, .. } = statement {
                    if ty.is_none() {
                        *ty = inferred_parameters.iter().find(|parameter| &parameter.name == name).map(|parameter| parameter.ty.clone());
                    }
                }
            }
        }
        // Clone a directly displayed Owned value before capturing the bindings.
        // A helper consuming a binding still requires the user's explicit clone.
        if let Some(ty) = &output {
            let Some(Statement::Expr(value)) = function.body.pop() else {
                return error("E_SHELL_INPUT", "expected a final expression");
            };
            // Awaiting expressions produce a fresh result. Keep their control
            // structure visible to lowering instead of nesting it in clone().
            let value = if asynchronous && celc_async_mir::control::has_await(&value) { value } else { clone_expr(value) };
            function.body.push(Statement::Let { name: RESULT.into(), ty: Some(ty.clone()), value });
        }
        // Each retained value is an independently typed local, not a field in
        // a synthetic native struct. These reads also make ordinary ownership
        // checking reject a binding consumed earlier in the submission.
        let captures = parameters.iter().enumerate().map(|(index, parameter)| Parameter {
            name: format!("{PREFIX}binding_{index}"), ty: parameter.ty.clone(),
        }).collect::<Vec<_>>();
        for (parameter, capture) in parameters.iter().zip(&captures) {
            function.body.push(Statement::Let { name: capture.name.clone(), ty: Some(capture.ty.clone()),
                value: clone_expr(Expr::Variable(parameter.name.clone())) });
        }
        function.output = output;
        function.body.push(Statement::Return(output_shape.as_ref().map(|_| Expr::Variable(RESULT.into()))));
        let executable = if let Some(actors) = &prepared.actors {
            managed_session(program, actors, &captures, self.config.io.is_some(), self.config.allow_node)?
        } else {
            verified_session(program, &captures,effects,self.pure_observer)?
        };
        if self.config.check_only {
            self.bindings = parameters.into_iter().zip(shapes).map(|(parameter, shape)| Binding { parameter, shape }).collect();
            self.reply_selectors = selectors;
            self.shared=prepared.shared;self.retain_callables(candidate_registry);
            self.definitions.extend(pending_lambdas);
            self.prune_anonymous();
            return Ok((Execution { outcome: crate::asynchronous::empty_outcome(), result_type: displayed_output, checked_only: true }, output_shape));
        }
        let mut options = self.config.options.clone();
        options.deadline = Some(Instant::now().checked_add(self.config.request_timeout).ok_or_else(|| vec![
            Diagnostic::new("shell", "E_ARGUMENTS", "per-submission timeout is too large")])?);
        // Old committed values remain alive during execution and count against
        // the memory allowance in addition to VM arguments/registers/results.
        options.max_memory_bytes = options.max_memory_bytes.saturating_sub(self.stored_bytes);
        let deadline = options.deadline;
        if let Some(compilation)=prepared.backend{
            if let Some(backend)=self.shared_backend.as_mut(){backend.install(compilation)}else{cel_nested_vm::shared_session::Backend::new(compilation).map(|backend|self.shared_backend=Some(backend))}
                .map_err(|e|vec![Diagnostic::new("shell",e.code(),e.to_string())])?;
        }
        self.shared=prepared.shared;
        let resource_bytes=if asynchronous{0}else{self.shared_stats().retained_bytes};
        options.max_memory_bytes=options.max_memory_bytes.saturating_sub(resource_bytes);
        let _sched_guard = celc_mir::atom::enter_scheduler_count(self.config.schedulers);
        let returned = executable.run(incoming_values, options,self.shared_backend.as_mut(), &mut self.actor_runtime,self.config.schedulers,self.config.max_actors,self.config.io.clone(),|service|{
            let names=self.code_names.clone();
            crate::code_server::attach_live(service,&self.config.code_path,Some(self.config.module_root.clone()),
                move||names.read().unwrap_or_else(|e|e.into_inner()).clone(),None,None)
        })?;
        let mut outcome = returned.outcome;
        outcome.stats.peak_memory_bytes = outcome.stats.peak_memory_bytes.saturating_add(self.stored_bytes).saturating_add(resource_bytes);
        if outcome.error.is_none() {
            if returned.bindings.len() != parameters.len() {
                return error("E_SHELL_STATE", "Shell binding count mismatch");
            }
            let mut values = returned.bindings.into_iter();
            let mut candidate = Vec::new();
            let mut candidate_values = Vec::new();
            let mut stored_bytes = 0usize;
            for (parameter, shape) in parameters.into_iter().zip(shapes) {
                let value = values.next().expect("validated result count");
                // The selected session executor already validated this value against the
                // independently typed return slot under its return budget.
                stored_bytes = stored_bytes.checked_add(value_bytes(&value)?).ok_or_else(|| vec![
                    Diagnostic::new("shell", "E_MEMORY", "Shell binding storage overflow")])?;
                candidate.push(Binding { parameter, shape });
                candidate_values.push(value);
            }
            let failure = if self.config.options.cancel.as_ref().is_some_and(|cancel|
                cancel.load(std::sync::atomic::Ordering::Acquire)) {
                Some(cel_nested_vm::eval::Error::Cancelled)
            } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                Some(cel_nested_vm::eval::Error::DeadlineExceeded)
            } else if stored_bytes.saturating_add(self.shared_stats().retained_bytes) > self.config.options.max_memory_bytes {
                Some(cel_nested_vm::eval::Error::MemoryExceeded)
            } else { None };
            if let Some(error) = failure {
                outcome.error = Some(error);
                outcome.reply = None;
            } else {
                self.bindings = candidate;
                self.reply_selectors = selectors;
                self.values = candidate_values;
                self.stored_bytes = stored_bytes;
            }
        }
        self.collect_shared()?;
        // Shared effects already committed to a reachable cell also retain
        // their callable recipes, even when the surrounding snippet failed.
        self.retain_callables(candidate_registry);
        self.definitions.extend(pending_lambdas);self.prune_anonymous();
        Ok((Execution { outcome, result_type: displayed_output, checked_only: false }, output_shape))
    }
    fn define(&mut self, source: &str, parsed: Program, macros: MacroDefinitions) -> Result<Execution> {
        if parsed.module.is_some() || !parsed.imports.is_empty() {
            return error("E_SHELL_PROFILE", "use load(\"app.math\") to import a module into the Shell");
        }
        let mut additions = BTreeMap::new();
        for t in parsed.traits{let key=format!("trait {}",t.name);if additions.insert(key,StoredDefinition{declaration:Definition::Trait(t),source:source.into()}).is_some(){return error("E_SHELL_DEFINITION","duplicate trait");}}
        for mut implementation in parsed.impls {
            if implementation.is_inherent() {
                let owner = celc_parser::bounds::type_text(&implementation.for_type);
                let methods = std::mem::take(&mut implementation.methods);
                for method in methods {
                    let key = format!("impl {owner}::{}", method.name);
                    let declaration = Definition::Impl(celc_parser::ImplDecl {
                        methods: vec![method],
                        ..implementation.clone()
                    });
                    if additions.insert(key, StoredDefinition { declaration, source: source.into() }).is_some() {
                        return error("E_SHELL_DEFINITION", "duplicate inherent method");
                    }
                }
            } else {
                let key = format!("impl {} for {:?}", implementation.trait_name, implementation.for_type);
                let declaration = Definition::Impl(implementation);
                if additions.insert(key, StoredDefinition { declaration, source: source.into() }).is_some() {
                    return error("E_SHELL_DEFINITION", "duplicate impl");
                }
            }
        }
        for declaration in parsed.types {
            let key = format!("type {}", type_name(&declaration));
            if additions.insert(key, StoredDefinition { declaration: Definition::Type(declaration), source: source.into() }).is_some() {
                return error("E_SHELL_DEFINITION", "duplicate type in submission");
            }
        }
        for declaration in parsed.aliases {
            let key = format!("type {}", declaration.name);
            if additions.insert(key, StoredDefinition { declaration: Definition::Alias(declaration), source: source.into() }).is_some() {
                return error("E_SHELL_DEFINITION", "duplicate type in submission");
            }
        }
        for item in parsed.items {
            let function = match item {
                Item::Actor(actor) => {
                    let key = format!("actor {}", actor.name);
                    if additions.insert(key, StoredDefinition { declaration: Definition::Actor(actor), source: source.into() }).is_some() {
                        return error("E_SHELL_DEFINITION", "duplicate Actor in submission");
                    }
                    continue;
                }
                Item::Function(function) => function,
            };
            let key = if let Some(name)=celc_parser::constant_name(&function.name){
                if self.bindings.iter().any(|binding|binding.parameter.name==name)
                    ||self.definitions.contains_key(&format!("fn {name}")){
                    return error("E_SHELL_DEFINITION",format!("constant {name} conflicts with a session name"));
                }
                format!("const {name}")
            }else{
                if self.definitions.contains_key(&format!("const {}", function.name)){
                    return error("E_SHELL_DEFINITION",format!("{} is already a constant",function.name));
                }
                format!("fn {}", function.name)
            };
            if additions.insert(key, StoredDefinition { declaration: Definition::Function(function), source: source.into() }).is_some() {
                return error("E_SHELL_DEFINITION", "duplicate function in submission");
            }
        }
        let keys = self.definitions.keys().chain(additions.keys()).collect::<BTreeSet<_>>();
        if self.pure_observer && keys.len() > OBSERVER_SLOTS {
            return error("E_SOURCE_LIMIT", "Observer shell definition budget reached");
        }
        let mut program = empty_program();
        let mut combined = String::new();
        let macro_bytes = macros.source_bytes();
        if macro_bytes > MAX_SOURCE_BYTES { return error("E_SOURCE_LIMIT", "active macro source exceeds source size limit"); }
        for key in keys {
            let definition = additions.get(key).unwrap_or_else(|| &self.definitions[key]);
            combined.push_str(&definition.source); combined.push('\n');
            if self.pure_observer && combined.len().saturating_add(macro_bytes) > OBSERVER_DEFINITION_BYTES {
                return error("E_SOURCE_LIMIT", "Observer shell definition budget reached");
            }
            if combined.len().saturating_add(macro_bytes) > MAX_SOURCE_BYTES {
                return error("E_SOURCE_LIMIT", "active declaration source exceeds source size limit");
            }
            definition.append_to(&mut program);
        }
        crate::check_source(&combined)?;
        program.items.push(Item::Function(entry(self.bindings.iter().map(|b|b.parameter.clone()).collect(), Vec::new())));
        let program = self.link(program, &mut ReplySelectors::new())?;
        let prepared=self.prepare_candidate(program)?;let bindings=self.validate_bindings(&prepared.program)?;let values=self.remap_values(&bindings);
        self.verify_candidate(&prepared)?;self.shared=prepared.shared;self.publish_callables(prepared.registry,bindings,values);
        self.definitions.extend(additions);
        self.macros = macros;
        self.prune_anonymous();
        Ok(Execution { outcome: crate::asynchronous::empty_outcome(), result_type: None, checked_only: self.config.check_only })
    }
}

fn restore_actor_type(ty: &celc_parser::Type) -> celc_parser::Type {
    use celc_parser::Type;
    if let Some((kind, actor)) = celc_actor::local_actor::reference_info(&ty.name) {
        let arguments = if actor.is_empty() { Vec::new() } else { vec![Type { name: actor.into(), arguments: Vec::new() }] };
        Type { name: kind.into(), arguments }
    } else {
        Type { name: ty.name.clone(), arguments: ty.arguments.iter().map(restore_actor_type).collect() }
    }
}

fn shared_capability(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Struct { name, fields } => name.starts_with("__cel_shared_ref_") || fields.iter().any(|(_, field)| shared_capability(field)),
        ValueShape::Enum { variants, .. } => variants.iter().any(|(_, payload)| payload.as_ref().is_some_and(shared_capability)),
        ValueShape::Vector(child) | ValueShape::Array(child, _) | ValueShape::Slice(child)
        | ValueShape::Map(child) | ValueShape::Option(child) => shared_capability(child),
        ValueShape::Result(ok, err) => shared_capability(ok) || shared_capability(err),
        _ => false,
    }
}

// Conservative logical storage of the retained tree, including Vec capacity.
// This is an in-process budget, not an allocator/RSS sandbox.
fn value_bytes(value: &Value) -> Result<usize> {
    let overflow = || vec![Diagnostic::new("shell", "E_MEMORY", "Shell value storage overflow")];
    let mut total = std::mem::size_of::<Value>();
    let mut add = |bytes: usize| -> Result<()> { total = total.checked_add(bytes).ok_or_else(overflow)?; Ok(()) };
    match value {
        Value::Text(text) => add(text.capacity())?, Value::Atom(name) => add(name.len())?, Value::Bytes(bytes) => add(bytes.capacity())?,
        Value::Array(values)|Value::Slice(values)|Value::Record(values) => {
            add(values.capacity().checked_mul(std::mem::size_of::<Value>()).ok_or_else(overflow)?)?;
            for child in values { add(value_bytes(child)? - std::mem::size_of::<Value>())?; }
        }
        Value::Vector { elements: values, capacity } => {
            let capacity = (*capacity).max(values.capacity());
            add(capacity.checked_mul(std::mem::size_of::<Value>()).ok_or_else(overflow)?)?;
            for child in values { add(value_bytes(child)? - std::mem::size_of::<Value>())?; }
        }
        Value::Map(entries) => {
            add(entries.storage_bytes())?;
            for (key, value) in entries { add(value_bytes(key)? + value_bytes(value)? - std::mem::size_of::<(Value, Value)>())?; }
        }
        Value::Some(child)|Value::Ok(child)|Value::Err(child)|Value::Variant { payload: Some(child), .. } => add(value_bytes(child)?)?,
        _ => {},
    }
    Ok(total)
}


fn vec_term_type() -> celc_parser::Type {
    celc_parser::Type {
        name: "Vec".into(),
        arguments: vec![celc_parser::Type {
            name: "Term".into(),
            arguments: Vec::new(),
        }],
    }
}

fn clone_if_var(expr: Expr) -> Expr {
    match expr {
        Expr::Variable(name) => Expr::Call {
            callee: Box::new(Expr::Variable("str_clone".into())),
            arguments: vec![Expr::Variable(name)],
        },
        other => other,
    }
}

fn term_wrap(ctor: &str, arg: Expr) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Field {
            base: Box::new(Expr::Variable("std_term".into())),
            name: ctor.into(),
        }),
        arguments: vec![arg],
    }
}

fn is_term_expr(expr: &Expr, shapes: &BTreeMap<String, ValueShape>) -> bool {
    match expr {
        Expr::Variable(name) if name == "Term::Nil" => true,
        Expr::Variable(name) => matches!(
            shapes.get(name),
            Some(ValueShape::Enum { name, variants })
                if variants.len() == 21
                    && (name == celc_async_mir::builtins::STD_TERM_MANGLED || name == "Term")
        ),
        Expr::Call { callee, .. } => match callee.as_ref() {
            Expr::Field { base, .. } => {
                matches!(base.as_ref(), Expr::Variable(m) if matches!(m.as_str(), "term" | "std_term" | "Term"))
            }
            Expr::Variable(v) => v.split_once("::")
                .is_some_and(|(owner, _)| matches!(owner, "term" | "std_term" | "Term")),
            _ => false,
        },
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExprKind {
    I64,
    U64,
    Wide,
    Float,
    Bool,
    String,
    Atom,
    Char,
    Binary,
    Tuple,
    Array,
    Map,
    Term,
    Other(String),
}

fn shape_to_expr_kind(shape: &ValueShape) -> Option<ExprKind> {
    if crate::code_server::term::is_term_shape(shape) {
        return Some(ExprKind::Term);
    }
    Some(match shape {
        ValueShape::I64 => ExprKind::I64,
        ValueShape::U64 => ExprKind::U64,
        ValueShape::Wide(_) => ExprKind::Wide,
        ValueShape::Float(_) => ExprKind::Float,
        ValueShape::Bool => ExprKind::Bool,
        ValueShape::Text | ValueShape::HeapText => ExprKind::String,
        ValueShape::Atom => ExprKind::Atom,
        ValueShape::Char => ExprKind::Char,
        ValueShape::Binary => ExprKind::Binary,
        ValueShape::Struct { name, .. } => {
            if shape.is_tuple() {
                ExprKind::Tuple
            } else {
                ExprKind::Other(name.clone())
            }
        }
        ValueShape::Array(..) | ValueShape::Vector(_) | ValueShape::Slice(_) => ExprKind::Array,
        ValueShape::Map(_) => ExprKind::Map,
        _ => return None,
    })
}

fn infer_expr_kind(expr: &Expr, shapes: &BTreeMap<String, ValueShape>) -> Option<ExprKind> {
    if is_term_expr(expr, shapes) {
        return Some(ExprKind::Term);
    }
    match expr {
        Expr::Integer(_) => Some(ExprKind::I64),
        Expr::UnsignedInteger(_) => Some(ExprKind::U64),
        Expr::WideInteger(_) => Some(ExprKind::Wide),
        Expr::Float(_) => Some(ExprKind::Float),
        Expr::Boolean(_) => Some(ExprKind::Bool),
        Expr::String(_) => Some(ExprKind::String),
        Expr::Atom(_) => Some(ExprKind::Atom),
        Expr::Char(_) => Some(ExprKind::Char),
        Expr::BinaryLiteral(_) => Some(ExprKind::Binary),
        Expr::Group(inner) => infer_expr_kind(inner, shapes),
        Expr::Unary { operator, operand } if operator == "-" || operator == "+" => {
            infer_expr_kind(operand, shapes)
        }
        Expr::Unary { operator, .. } if operator == "not" || operator == "!" => Some(ExprKind::Bool),
        Expr::Record { name, .. } => {
            if name == celc_parser::TUPLE_TYPE {
                Some(ExprKind::Tuple)
            } else {
                Some(ExprKind::Other(name.clone()))
            }
        }
        Expr::Array(_) => Some(ExprKind::Array),
        Expr::MapLiteral(_) => Some(ExprKind::Map),
        Expr::Variable(name) => shapes.get(name).and_then(shape_to_expr_kind),
        _ => None,
    }
}

fn is_heterogeneous<'a>(
    exprs: impl Iterator<Item = &'a Expr>,
    shapes: &BTreeMap<String, ValueShape>,
) -> bool {
    let mut first: Option<ExprKind> = None;
    for expr in exprs {
        if let Some(kind) = infer_expr_kind(expr, shapes) {
            match &first {
                None => first = Some(kind),
                Some(prev) if *prev != kind => return true,
                _ => {}
            }
        }
    }
    false
}

fn unwrap_ok_term(call: Expr, seq: &mut usize) -> Expr {
    let ok_var = format!("__cel_shell_term_ok_{}", *seq);
    *seq += 1;
    Expr::Case {
        scrutinee: Box::new(call),
        arms: vec![
            celc_parser::MatchArm {
                pattern: celc_parser::Pattern::Variant {
                    name: "Ok".into(),
                    binding: Some(ok_var.clone()),
                },
                body: vec![Statement::Expr(Expr::Variable(ok_var))],
            },
            celc_parser::MatchArm {
                pattern: celc_parser::Pattern::Wildcard,
                body: vec![Statement::Expr(Expr::Call {
                    callee: Box::new(Expr::Field {
                        base: Box::new(Expr::Variable("std_term".into())),
                        name: "nil".into(),
                    }),
                    arguments: Vec::new(),
                })],
            },
        ],
    }
}

fn build_term_seq(
    empty_fn: &str,
    push_fn: &str,
    items: Vec<Expr>,
    shapes: &BTreeMap<String, ValueShape>,
    seq: &mut usize,
) -> Expr {
    let mut acc = Expr::Call {
        callee: Box::new(Expr::Field {
            base: Box::new(Expr::Variable("std_term".into())),
            name: empty_fn.into(),
        }),
        arguments: Vec::new(),
    };
    if items.is_empty() {
        return acc;
    }
    let mut body = Vec::with_capacity(items.len() + 2);
    let mut cur = format!("__cel_shell_term_acc_{}", *seq);
    *seq += 1;
    body.push(Statement::Let {
        name: cur.clone(),
        ty: None,
        value: acc,
    });
    for item in items {
        let encoded = encode_term_arg(item, shapes, seq);
        let next = format!("__cel_shell_term_acc_{}", *seq);
        *seq += 1;
        let pushed = Expr::Call {
            callee: Box::new(Expr::Field {
                base: Box::new(Expr::Variable("std_term".into())),
                name: push_fn.into(),
            }),
            arguments: vec![Expr::Variable(cur), encoded],
        };
        body.push(Statement::Let {
            name: next.clone(),
            ty: None,
            value: unwrap_ok_term(pushed, seq),
        });
        cur = next;
    }
    body.push(Statement::Expr(Expr::Variable(cur)));
    acc = Expr::Case {
        scrutinee: Box::new(Expr::Boolean(true)),
        arms: vec![celc_parser::MatchArm {
            pattern: celc_parser::Pattern::Wildcard,
            body,
        }],
    };
    acc
}

fn build_term_map(
    entries: Vec<(Expr, Expr)>,
    shapes: &BTreeMap<String, ValueShape>,
    seq: &mut usize,
) -> Expr {
    let empty = Expr::Call {
        callee: Box::new(Expr::Field {
            base: Box::new(Expr::Variable("std_term".into())),
            name: "empty_map".into(),
        }),
        arguments: Vec::new(),
    };
    if entries.is_empty() {
        return empty;
    }
    let mut body = Vec::with_capacity(entries.len() + 2);
    let mut cur = format!("__cel_shell_term_map_{}", *seq);
    *seq += 1;
    body.push(Statement::Let {
        name: cur.clone(),
        ty: None,
        value: empty,
    });
    for (k, v) in entries {
        let encoded = encode_term_arg(v, shapes, seq);
        let next = format!("__cel_shell_term_map_{}", *seq);
        *seq += 1;
        let put = Expr::Call {
            callee: Box::new(Expr::Field {
                base: Box::new(Expr::Variable("std_term".into())),
                name: "put".into(),
            }),
            arguments: vec![Expr::Variable(cur), k, encoded],
        };
        body.push(Statement::Let {
            name: next.clone(),
            ty: None,
            value: unwrap_ok_term(put, seq),
        });
        cur = next;
    }
    body.push(Statement::Expr(Expr::Variable(cur)));
    Expr::Case {
        scrutinee: Box::new(Expr::Boolean(true)),
        arms: vec![celc_parser::MatchArm {
            pattern: celc_parser::Pattern::Wildcard,
            body,
        }],
    }
}

fn encode_term_arg(arg: Expr, shapes: &BTreeMap<String, ValueShape>, seq: &mut usize) -> Expr {
    if is_term_expr(&arg, shapes) {
        return arg;
    }
    match arg {
        Expr::Group(inner) => encode_term_arg(*inner, shapes, seq),
        Expr::Unary { operator, operand } if operator == "-" || operator == "+" => {
            let ctor = match operand.as_ref() {
                Expr::Float(_) => "float",
                Expr::WideInteger(_) => "i128",
                _ => "int",
            };
            term_wrap(ctor, Expr::Unary { operator, operand })
        }
        Expr::Integer(_) => term_wrap("int", arg),
        Expr::UnsignedInteger(_) => term_wrap("uint", arg),
        Expr::WideInteger(_) => term_wrap("i128", arg),
        Expr::Boolean(_) => term_wrap("bool", arg),
        Expr::Float(_) => term_wrap("float", arg),
        Expr::String(_) => term_wrap("str", arg),
        Expr::Atom(_) => term_wrap("atom", arg),
        Expr::Char(_) => term_wrap("char", arg),
        Expr::BinaryLiteral(_) => term_wrap("bin", arg),
        Expr::Record { name, fields } if name == celc_parser::TUPLE_TYPE => {
            let items = fields.into_iter().map(|(_, v)| v).collect();
            build_term_seq("empty_tuple", "tuple_push", items, shapes, seq)
        }
        Expr::Array(items) => build_term_seq("empty_list", "push", items, shapes, seq),
        Expr::MapLiteral(entries)
            if entries
                .iter()
                .all(|(k, _)| matches!(infer_expr_kind(k, shapes), Some(ExprKind::Atom))) =>
        {
            build_term_map(entries, shapes, seq)
        }
        Expr::Variable(ref name) => match shapes.get(name) {
            Some(ValueShape::HeapText | ValueShape::Text) => term_wrap("str", clone_if_var(arg)),
            Some(ValueShape::U64) => term_wrap("uint", arg),
            Some(ValueShape::Bool) => term_wrap("bool", arg),
            Some(ValueShape::Float(celc_parser::float::FloatKind::F32)) => term_wrap("f32", arg),
            Some(ValueShape::Float(_)) => term_wrap("float", arg),
            Some(ValueShape::Atom) => term_wrap("atom", arg),
            Some(ValueShape::Char) => term_wrap("char", arg),
            Some(ValueShape::Binary) => term_wrap("bin", arg),
            _ => term_wrap("int", arg),
        },
        other => term_wrap("int", other),
    }
}

fn build_vec_term_expr(
    items: Vec<Expr>,
    shapes: &BTreeMap<String, ValueShape>,
    seq: &mut usize,
) -> Expr {
    let tmp = format!("__cel_shell_het_vec_{}", *seq);
    *seq += 1;
    let mut body = Vec::with_capacity(items.len() + 2);
    body.push(Statement::Let {
        name: tmp.clone(),
        ty: Some(vec_term_type()),
        value: Expr::Call {
            callee: Box::new(Expr::Variable("vec_new".into())),
            arguments: Vec::new(),
        },
    });
    for item in items {
        let encoded = encode_term_arg(item, shapes, seq);
        body.push(Statement::Expr(Expr::Call {
            callee: Box::new(Expr::Variable("vec_push".into())),
            arguments: vec![Expr::Variable(tmp.clone()), encoded],
        }));
    }
    body.push(Statement::Expr(Expr::Variable(tmp)));
    Expr::Case {
        scrutinee: Box::new(Expr::Boolean(true)),
        arms: vec![celc_parser::MatchArm {
            pattern: celc_parser::Pattern::Wildcard,
            body,
        }],
    }
}

fn build_apply_expr(
    module_expr: Expr,
    function_expr: Expr,
    args: Vec<Expr>,
    shapes: &BTreeMap<String, ValueShape>,
    seq: &mut usize,
) -> Expr {
    let tmp = format!("__cel_shell_dyn_args_{}", *seq);
    *seq += 1;
    let mut body = Vec::with_capacity(args.len() + 2);
    body.push(Statement::Let {
        name: tmp.clone(),
        ty: Some(vec_term_type()),
        value: Expr::Call {
            callee: Box::new(Expr::Variable("vec_new".into())),
            arguments: Vec::new(),
        },
    });
    for arg in args {
        let encoded = encode_term_arg(arg, shapes, seq);
        body.push(Statement::Expr(Expr::Call {
            callee: Box::new(Expr::Variable("vec_push".into())),
            arguments: vec![Expr::Variable(tmp.clone()), encoded],
        }));
    }
    body.push(Statement::Expr(Expr::Call {
        callee: Box::new(Expr::Variable("std::code::apply".into())),
        arguments: vec![module_expr, function_expr, Expr::Variable(tmp)],
    }));
    Expr::Case {
        scrutinee: Box::new(Expr::Boolean(true)),
        arms: vec![celc_parser::MatchArm {
            pattern: celc_parser::Pattern::Wildcard,
            body,
        }],
    }
}

fn rewrite_dyn_stmts(
    stmts: &mut [Statement],
    atom_bindings: &mut BTreeSet<String>,
    shapes: &BTreeMap<String, ValueShape>,
    shadowed: &BTreeSet<String>,
    seq: &mut usize,
    used_term: &mut bool,
) {
    for stmt in stmts {
        match stmt {
            Statement::Let { name, ty, value } => {
                rewrite_dyn_expr(value, atom_bindings, shapes, shadowed, seq, used_term);
                let is_atom = ty.as_ref().is_some_and(|t| t.name == "atom" && t.arguments.is_empty())
                    || matches!(value, Expr::Atom(_))
                    || matches!(value, Expr::Variable(v) if atom_bindings.contains(v));
                if is_atom {
                    atom_bindings.insert(name.clone());
                } else {
                    atom_bindings.remove(name);
                }
            }
            Statement::Return(Some(e)) | Statement::Expr(e) => {
                rewrite_dyn_expr(e, atom_bindings, shapes, shadowed, seq, used_term);
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(inner) => {
                let mut local = atom_bindings.clone();
                rewrite_dyn_stmts(inner, &mut local, shapes, shadowed, seq, used_term);
            }
            Statement::If { condition, then_body, else_body } => {
                rewrite_dyn_expr(condition, atom_bindings, shapes, shadowed, seq, used_term);
                let mut t = atom_bindings.clone();
                rewrite_dyn_stmts(then_body, &mut t, shapes, shadowed, seq, used_term);
                let mut e = atom_bindings.clone();
                rewrite_dyn_stmts(else_body, &mut e, shapes, shadowed, seq, used_term);
            }
            Statement::While { condition, body } => {
                rewrite_dyn_expr(condition, atom_bindings, shapes, shadowed, seq, used_term);
                let mut b = atom_bindings.clone();
                rewrite_dyn_stmts(body, &mut b, shapes, shadowed, seq, used_term);
            }
            Statement::For { name, iterable, body } => {
                rewrite_dyn_expr(iterable, atom_bindings, shapes, shadowed, seq, used_term);
                let mut b = atom_bindings.clone();
                b.remove(name);
                rewrite_dyn_stmts(body, &mut b, shapes, shadowed, seq, used_term);
            }
            Statement::Match { scrutinee, arms } => {
                rewrite_dyn_expr(scrutinee, atom_bindings, shapes, shadowed, seq, used_term);
                for arm in arms {
                    let mut b = atom_bindings.clone();
                    rewrite_dyn_stmts(&mut arm.body, &mut b, shapes, shadowed, seq, used_term);
                }
            }
        }
    }
}

fn rewrite_dyn_expr(
    expr: &mut Expr,
    atom_bindings: &BTreeSet<String>,
    shapes: &BTreeMap<String, ValueShape>,
    shadowed: &BTreeSet<String>,
    seq: &mut usize,
    used_term: &mut bool,
) {
    match expr {
        Expr::Call { callee, arguments } => {
            if let Expr::Variable(name) = callee.as_ref() {
                if name == "apply"
                    && arguments.len() == 3
                    && !shadowed.contains("apply")
                    && matches!(arguments[2], Expr::Array(_))
                {
                    *used_term = true;
                    let mut drained = std::mem::take(arguments).into_iter();
                    let mut m = drained.next().unwrap();
                    let mut f = drained.next().unwrap();
                    let Expr::Array(mut items) = drained.next().unwrap() else { unreachable!() };
                    rewrite_dyn_expr(&mut m, atom_bindings, shapes, shadowed, seq, used_term);
                    rewrite_dyn_expr(&mut f, atom_bindings, shapes, shadowed, seq, used_term);
                    for item in &mut items {
                        rewrite_dyn_expr(item, atom_bindings, shapes, shadowed, seq, used_term);
                    }
                    *expr = build_apply_expr(m, f, items, shapes, seq);
                    return;
                }
            }
            for arg in arguments.iter_mut() {
                rewrite_dyn_expr(arg, atom_bindings, shapes, shadowed, seq, used_term);
            }
            if let Expr::Variable(name) = callee.as_ref() {
                if name == "eval" && arguments.len() == 1 && !shadowed.contains("eval") {
                    arguments[0] = clone_if_var(std::mem::replace(&mut arguments[0], Expr::Boolean(false)));
                    **callee = Expr::Variable("std::code::eval".into());
                    return;
                }
                if name == "apply" && arguments.len() == 3 && !shadowed.contains("apply") {
                    *used_term = true;
                    **callee = Expr::Variable("std::code::apply".into());
                    return;
                }
            }
            let target = match callee.as_ref() {
                Expr::Variable(path) => path.split_once("::").filter(|(_, name)| !name.contains("::")),
                Expr::Field { base, name } => match base.as_ref() {
                    Expr::Variable(owner) => Some((owner.as_str(), name.as_str())),
                    _ => None,
                },
                _ => None,
            };
            if let Some((owner, name)) = target.filter(|(owner, _)| atom_bindings.contains(*owner)) {
                *used_term = true;
                let fun = if atom_bindings.contains(name) {
                    Expr::Variable(name.into())
                } else {
                    Expr::Atom(name.into())
                };
                *expr = build_apply_expr(Expr::Variable(owner.into()), fun, std::mem::take(arguments), shapes, seq);
                return;
            }
            rewrite_dyn_expr(callee, atom_bindings, shapes, shadowed, seq, used_term);
        }
        Expr::Case { scrutinee, arms } => {
            rewrite_dyn_expr(scrutinee, atom_bindings, shapes, shadowed, seq, used_term);
            for arm in arms {
                let mut b = atom_bindings.clone();
                rewrite_dyn_stmts(&mut arm.body, &mut b, shapes, shadowed, seq, used_term);
            }
        }
        Expr::Try(t) => {
            let mut b1 = atom_bindings.clone();
            rewrite_dyn_stmts(&mut t.body, &mut b1, shapes, shadowed, seq, used_term);
            if let Some((_, e)) = &mut t.of_matcher {
                rewrite_dyn_expr(e, atom_bindings, shapes, shadowed, seq, used_term);
            }
            if let Some((_, _, e)) = &mut t.catch_matcher {
                rewrite_dyn_expr(e, atom_bindings, shapes, shadowed, seq, used_term);
            }
            let mut b2 = atom_bindings.clone();
            rewrite_dyn_stmts(&mut t.after_body, &mut b2, shapes, shadowed, seq, used_term);
        }
        Expr::Typed { expression, .. }
        | Expr::Unary { operand: expression, .. }
        | Expr::Field { base: expression, .. }
        | Expr::Group(expression) => rewrite_dyn_expr(expression, atom_bindings, shapes, shadowed, seq, used_term),
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            rewrite_dyn_expr(left, atom_bindings, shapes, shadowed, seq, used_term);
            rewrite_dyn_expr(right, atom_bindings, shapes, shadowed, seq, used_term);
        }
        Expr::Record { fields, .. } => {
            for (_, v) in fields {
                rewrite_dyn_expr(v, atom_bindings, shapes, shadowed, seq, used_term);
            }
        }
        Expr::Array(items) => {
            if is_heterogeneous(items.iter(), shapes) {
                *used_term = true;
                let mut taken = std::mem::take(items);
                for item in &mut taken {
                    if !matches!(item, Expr::Array(_) | Expr::MapLiteral(_)) {
                        rewrite_dyn_expr(item, atom_bindings, shapes, shadowed, seq, used_term);
                    }
                }
                *expr = build_vec_term_expr(taken, shapes, seq);
            } else {
                for item in items {
                    rewrite_dyn_expr(item, atom_bindings, shapes, shadowed, seq, used_term);
                }
            }
        }
        Expr::BinaryLiteral(items) => {
            for item in items {
                rewrite_dyn_expr(item, atom_bindings, shapes, shadowed, seq, used_term);
            }
        }
        Expr::MapLiteral(entries) => {
            if is_heterogeneous(entries.iter().map(|(_, v)| v), shapes) {
                *used_term = true;
                for (k, v) in entries.iter_mut() {
                    rewrite_dyn_expr(k, atom_bindings, shapes, shadowed, seq, used_term);
                    if !matches!(v, Expr::Array(_) | Expr::MapLiteral(_)) {
                        rewrite_dyn_expr(v, atom_bindings, shapes, shadowed, seq, used_term);
                    }
                    let owned = std::mem::replace(v, Expr::Boolean(false));
                    *v = encode_term_arg(owned, shapes, seq);
                }
            } else {
                for (k, v) in entries {
                    rewrite_dyn_expr(k, atom_bindings, shapes, shadowed, seq, used_term);
                    rewrite_dyn_expr(v, atom_bindings, shapes, shadowed, seq, used_term);
                }
            }
        }
        Expr::Slice { base, start, end } => {
            rewrite_dyn_expr(base, atom_bindings, shapes, shadowed, seq, used_term);
            if let Some(s) = start { rewrite_dyn_expr(s, atom_bindings, shapes, shadowed, seq, used_term); }
            if let Some(e) = end { rewrite_dyn_expr(e, atom_bindings, shapes, shadowed, seq, used_term); }
        }
        _ => {}
    }
}
