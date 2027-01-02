//! Serialized code management for one VM. An image is published only after verification.
use cel_nested_vm::{DynamicArgs, DynamicReturnAdapter};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{atomic::Ordering, Arc, RwLock},
};
use cel_nested_vm::{eval::Program, owned_async, scheduled_actor::{code::DynamicApplyPlan, Service}, DynamicModule};
use celc_mir::{
    atom::AtomId,
    nested::Signature,
    sum_layout::{Value, ValueShape},
};
use celc_parser::Item;
use celc_project::code_path::{self, CodePath};
#[path = "code_term.rs"]
pub(crate) mod term;
#[cfg(test)]
#[path = "code_server_tests.rs"]
mod tests;
type Sources = BTreeMap<String, String>;
type Result<T> = std::result::Result<T, String>;

type ModuleSnapshot = Arc<RwLock<HashMap<AtomId, Arc<Image>>>>;

struct AtomExport {
    symbol: String,
    sig: Signature,
    target_id: Option<usize>,
    scalar_tag: Option<Option<u32>>,
}
struct Image {
    executable: Program,
    dynamic: Option<DynamicModule>,
    signatures: HashMap<String, Signature>,
    atom_exports: HashMap<(AtomId, u8), AtomExport>,
    exports: Vec<String>,
    managed: Option<celc_parser::Program>,
    managed_exports: std::collections::HashSet<(String, usize)>,
    dependencies: Vec<String>,
}
impl Image {
    fn resolve_symbol(&self, function: &str, arity: usize) -> Option<(&str, &Signature)> {
        let overloaded = format!("{function}__cel_arity_{arity}");
        if let Some((key, sig)) = self.signatures.get_key_value(&overloaded) {
            return Some((key.as_str(), sig));
        }
        self.signatures
            .get_key_value(function)
            .filter(|(_, sig)| sig.parameters.len() == arity)
            .map(|(key, sig)| (key.as_str(), sig))
    }
    fn resolve_atom(&self, function: AtomId, arity: usize) -> Option<&AtomExport> {
        let arity = u8::try_from(arity).ok()?;
        self.atom_exports.get(&(function, arity))
    }
    fn is_in_use(this: &Arc<Self>) -> bool {
        Arc::strong_count(this) > 1
            || this.dynamic.as_ref().is_some_and(DynamicModule::is_in_use)
    }
}

fn apply_image(
    image: &Image,
    function: AtomId,
    elements: &[Value],
    options: owned_async::Options,
    result_shape: Option<&ValueShape>,
) -> Result<Value> {
    let entry = match image.resolve_atom(function, elements.len()) {
        Some(entry) => entry,
        None => {
            if image.managed.is_some()
                && image.managed_exports.contains(&(function.as_str().to_owned(), elements.len()))
            {
                return Err("dynamic apply requires a synchronous module".into());
            }
            return Err("function is private, generic, missing or arity differs".into());
        }
    };
    let (symbol, sig) = (entry.symbol.as_str(), &entry.sig);
    let flavor = term::TermFlavor::from_result_shape(result_shape);
    let mut call_args = Vec::with_capacity(elements.len());
    for (arg_term, shape) in elements.iter().zip(&sig.parameters) {
        call_args.push(term::term_to_value(arg_term, shape, &flavor)?);
    }
    let outcome = image.executable.run(
        symbol,
        &call_args,
        crate::Options {
            max_depth: options.max_depth,
            max_memory_bytes: options.max_memory_bytes,
            max_output_bytes: options.max_output_bytes,
            cancel: options.cancel,
            deadline: options.deadline,
        },
    );
    if let Some(error) = outcome.error {
        return Err(error.to_string());
    }
    match (sig.result.as_ref(), outcome.reply.as_ref()) {
        (Some(shape), Some(value)) => term::value_to_term(value, shape, &flavor),
        (None, None) => Ok(term::term_nil()),
        _ => Err("invalid return value".into()),
    }
}

fn collect_stmt_refs(stmts: &[celc_parser::Statement], out: &mut std::collections::HashSet<String>) {
    fn walk_expr(expr: &celc_parser::Expr, out: &mut std::collections::HashSet<String>) {
        if let celc_parser::Expr::Variable(name) = expr {
            out.insert(name.clone());
        }
        celc_parser::ast_walk::visit_children(expr, &mut |child| walk_expr(child, out));
    }
    for stmt in stmts {
        match stmt {
            celc_parser::Statement::Let { value, .. }
            | celc_parser::Statement::Return(Some(value))
            | celc_parser::Statement::Expr(value) => walk_expr(value, out),
            celc_parser::Statement::Return(None)
            | celc_parser::Statement::Break
            | celc_parser::Statement::Continue => {}
            celc_parser::Statement::If { condition, then_body, else_body } => {
                walk_expr(condition, out);
                collect_stmt_refs(then_body, out);
                collect_stmt_refs(else_body, out);
            }
            celc_parser::Statement::While { condition, body } => {
                walk_expr(condition, out);
                collect_stmt_refs(body, out);
            }
            celc_parser::Statement::For { iterable, body, .. } => {
                walk_expr(iterable, out);
                collect_stmt_refs(body, out);
            }
            celc_parser::Statement::Match { scrutinee, arms } => {
                walk_expr(scrutinee, out);
                for arm in arms {
                    collect_stmt_refs(&arm.body, out);
                }
            }
            celc_parser::Statement::Block(inner) => collect_stmt_refs(inner, out),
        }
    }
}

fn foreign_base_key(sym: &str) -> &str {
    let sym = sym.split("__cel_default_").next().unwrap_or(sym);
    sym.split("__cel_arity_").next().unwrap_or(sym)
}

/// Prune unreferenced foreign (`__cel_mod_*`) functions pulled in from imported
/// modules (such as unused `std.term` helpers linked only for `module_info`) while
/// retaining 100% of the target module's own declarations for full semantic checking.
fn prune_unreachable_foreign_functions(ast: &mut celc_parser::Program) {
    let mut foreign_bodies: HashMap<String, usize> = HashMap::new();
    let mut siblings_by_base: HashMap<String, Vec<String>> = HashMap::new();
    for (idx, item) in ast.items.iter().enumerate() {
        if let Item::Function(f) = item {
            if f.name.starts_with("__cel_mod_") {
                foreign_bodies.insert(f.name.clone(), idx);
                siblings_by_base
                    .entry(foreign_base_key(&f.name).to_owned())
                    .or_default()
                    .push(f.name.clone());
            }
        }
    }
    if foreign_bodies.is_empty() {
        return;
    }

    let mut root_refs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &ast.items {
        match item {
            Item::Function(f) if !f.name.starts_with("__cel_mod_") => {
                collect_stmt_refs(&f.body, &mut root_refs);
            }
            Item::Actor(a) => {
                for field in &a.state {
                    collect_stmt_refs(
                        std::slice::from_ref(&celc_parser::Statement::Expr(field.initial.clone())),
                        &mut root_refs,
                    );
                }
                for h in &a.handlers {
                    collect_stmt_refs(&h.body, &mut root_refs);
                }
                for u in &a.upgrades {
                    collect_stmt_refs(&u.body, &mut root_refs);
                }
            }
            _ => {}
        }
    }
    for tr in &ast.traits {
        for m in &tr.methods {
            collect_stmt_refs(&m.function.body, &mut root_refs);
        }
    }
    for imp in &ast.impls {
        for m in &imp.methods {
            collect_stmt_refs(&m.body, &mut root_refs);
        }
    }

    let mut keep_foreign: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut worklist: Vec<String> = Vec::new();
    let enqueue = |ident: &str,
                   siblings_by_base: &HashMap<String, Vec<String>>,
                   keep: &mut std::collections::HashSet<String>,
                   wl: &mut Vec<String>| {
        let base = foreign_base_key(ident);
        if let Some(group) = siblings_by_base.get(base) {
            for sym in group {
                if keep.insert(sym.clone()) {
                    wl.push(sym.clone());
                }
            }
        }
    };

    for r in &root_refs {
        enqueue(r, &siblings_by_base, &mut keep_foreign, &mut worklist);
    }
    while let Some(sym) = worklist.pop() {
        if let Some(&idx) = foreign_bodies.get(&sym) {
            if let Item::Function(f) = &ast.items[idx] {
                let mut refs = std::collections::HashSet::new();
                collect_stmt_refs(&f.body, &mut refs);
                for r in &refs {
                    enqueue(r, &siblings_by_base, &mut keep_foreign, &mut worklist);
                }
            }
        }
    }

    ast.items.retain(|item| match item {
        Item::Function(f) if f.name.starts_with("__cel_mod_") => keep_foreign.contains(&f.name),
        _ => true,
    });
}

fn extract_sync_subgraph(
    ast: &celc_parser::Program,
    exports_set: &std::collections::HashSet<String>,
) -> (celc_parser::Program, std::collections::HashSet<(String, usize)>) {
    let mut non_sync: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut reverse_edges: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_syms: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &ast.items {
        match item {
            Item::Actor(a) => {
                all_syms.insert(a.name.clone());
                non_sync.insert(a.name.clone());
            }
            Item::Function(f) => {
                if f.name == "__cel_code_check" {
                    continue;
                }
                all_syms.insert(f.name.clone());
            }
        }
    }
    for item in &ast.items {
        let Item::Function(f) = item else { continue };
        if f.name == "__cel_code_check" {
            continue;
        }
        let mut refs = std::collections::HashSet::new();
        collect_stmt_refs(&f.body, &mut refs);
        for target in refs {
            if all_syms.contains(&target) {
                reverse_edges.entry(target).or_default().push(f.name.clone());
            }
        }
        if f.is_async {
            non_sync.insert(f.name.clone());
            continue;
        }
        let probe = celc_parser::Program {
            module: None,
            imports: Vec::new(),
            types: Vec::new(),
            aliases: Vec::new(),
            traits: Vec::new(),
            impls: Vec::new(),
            items: vec![Item::Function(f.clone())],
            spans: Default::default(),
        };
        if celc_actor::local_actor::uses_operations(&probe, false) {
            non_sync.insert(f.name.clone());
        }
    }
    let mut worklist: Vec<String> = non_sync.iter().cloned().collect();
    while let Some(sym) = worklist.pop() {
        if let Some(callers) = reverse_edges.get(&sym) {
            for caller in callers {
                if non_sync.insert(caller.clone()) {
                    worklist.push(caller.clone());
                }
            }
        }
    }
    let mut managed_exports = std::collections::HashSet::new();
    let mut sync_items = Vec::new();
    for item in &ast.items {
        let Item::Function(f) = item else { continue };
        if f.name == "__cel_code_check" {
            continue;
        }
        if non_sync.contains(&f.name) {
            if exports_set.contains(&f.name) {
                managed_exports.insert((
                    celc_parser::call_lowering::base_name(&f.name).to_owned(),
                    f.params.len(),
                ));
            }
        } else {
            sync_items.push(Item::Function(f.clone()));
        }
    }
    let sync_prog = celc_parser::Program {
        module: ast.module.clone(),
        imports: Vec::new(),
        types: ast.types.clone(),
        aliases: ast.aliases.clone(),
        traits: ast.traits.clone(),
        impls: ast.impls.clone(),
        items: sync_items,
        spans: ast.spans.clone(),
    };
    (sync_prog, managed_exports)
}

struct ModuleSlot {
    current: Arc<Image>,
    old: Option<Arc<Image>>,
    generation: u64,
}
#[derive(Default)]
struct Server {
    roots: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    package: Option<Arc<Sources>>,
    package_ccm: Option<Arc<BTreeMap<String, Vec<u8>>>>,
    dynamic_sources: Sources,
    dynamic_ccm: BTreeMap<String, Vec<u8>>,
    dynamic_filenames: BTreeMap<String, String>,
    linked: Arc<[String]>,
    images: BTreeMap<String, ModuleSlot>,
    snapshot: ModuleSnapshot,
}
fn diagnostics(errors: Vec<crate::Diagnostic>) -> String {
    errors
        .into_iter()
        .map(|e| format!("{}: {}", e.code, e.message))
        .collect::<Vec<_>>()
        .join("\n")
}
fn strings(iter: impl Iterator<Item = String>) -> Value {
    let elements = iter.map(Value::Text).collect::<Vec<_>>();
    Value::Vector {
        capacity: elements.len(),
        elements: elements.into(),
    }
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_with_ccm(
    service: &Service,
    path: &CodePath,
    root: Option<PathBuf>,
    io_root: Option<PathBuf>,
    linked: Arc<[String]>,
    package: Option<Arc<Sources>>,
    package_ccm: Option<Arc<BTreeMap<String, Vec<u8>>>>,
    application: Option<(String, String)>,
) -> crate::observer::Registration {
    attach_live_with_ccm(service, path, root, io_root, move || linked.clone(), package, package_ccm, application)
}
pub(crate) fn attach_live(
    service: &Service,
    path: &CodePath,
    root: Option<PathBuf>,
    linked: impl Fn() -> Arc<[String]> + Send + Sync + 'static,
    package: Option<Arc<Sources>>,
    application: Option<(String, String)>,
) -> crate::observer::Registration {
    attach_live_with_ccm(service, path, root.clone(), root, linked, package, None, application)
}
#[allow(clippy::too_many_arguments)]
fn attach_live_with_ccm(
    service: &Service,
    path: &CodePath,
    root: Option<PathBuf>,
    io_root: Option<PathBuf>,
    linked: impl Fn() -> Arc<[String]> + Send + Sync + 'static,
    package: Option<Arc<Sources>>,
    package_ccm: Option<Arc<BTreeMap<String, Vec<u8>>>>,
    application: Option<(String, String)>,
) -> crate::observer::Registration {
    let linked = Arc::new(linked);
    let mut inventory = crate::observer::Modules::new(linked.clone());
    inventory.app = application;
    let inventory = Arc::new(inventory);
    let registration =
        crate::observer::Registration::with_modules(service, package.clone(), inventory.clone());
    let start_observer = registration.starter();
    let stop_observer = registration.stopper();
    let snapshot: ModuleSnapshot = Arc::new(RwLock::new(HashMap::new()));
    let fast_snapshot = Arc::clone(&snapshot);
    service.set_code_fast_handler(move |args, result_shape| {
        let [Value::Atom(module_atom), Value::Atom(fn_atom), Value::Vector { elements, .. }] = args
        else {
            return DynamicApplyPlan::Immediate(Err(
                "apply expects (module: atom, function: atom, arguments: Vec<Term>)".into(),
            ));
        };
        let Some(image) = ({
            let Ok(guard) = fast_snapshot.read() else {
                return DynamicApplyPlan::LoadNeeded;
            };
            guard.get(module_atom).cloned().or_else(|| {
                let raw = module_atom.as_str();
                if raw.contains("::") {
                    let canon = code_path::canonical(raw);
                    AtomId::try_intern(canon).ok().and_then(|id| guard.get(&id).cloned())
                } else {
                    None
                }
            })
        }) else {
            return DynamicApplyPlan::LoadNeeded;
        };
        let Some(entry) = image.resolve_atom(*fn_atom, elements.len()) else {
            if image.managed.is_some()
                && image.managed_exports.contains(&(fn_atom.as_str().to_owned(), elements.len()))
            {
                return DynamicApplyPlan::Immediate(Err(
                    "dynamic apply requires a synchronous module".into(),
                ));
            }
            return DynamicApplyPlan::Immediate(Err(
                "function is private, generic, missing or arity differs".into(),
            ));
        };
        let Some(dynamic) = image.dynamic.as_ref() else {
            return DynamicApplyPlan::Immediate(Err(
                "dynamic apply requires a synchronous module".into(),
            ));
        };
        let Some(target_id) = entry.target_id else {
            return DynamicApplyPlan::Immediate(Err(
                "function is private, generic, missing or arity differs".into(),
            ));
        };
        let flavor = term::TermFlavor::from_result_shape(result_shape);
        let call_args = if elements.len() <= 4 {
            let mut slots: [Option<Value>; 4] = [None, None, None, None];
            for (idx, (arg_term, shape)) in elements.iter().zip(&entry.sig.parameters).enumerate() {
                match term::term_to_value(arg_term, shape, &flavor) {
                    Ok(val) => slots[idx] = Some(val),
                    Err(e) => return DynamicApplyPlan::Immediate(Err(e)),
                }
            }
            DynamicArgs::Small(slots, elements.len() as u8)
        } else {
            let mut vec = Vec::with_capacity(elements.len());
            for (arg_term, shape) in elements.iter().zip(&entry.sig.parameters) {
                match term::term_to_value(arg_term, shape, &flavor) {
                    Ok(val) => vec.push(val),
                    Err(e) => return DynamicApplyPlan::Immediate(Err(e)),
                }
            }
            DynamicArgs::Heap(vec)
        };
        let return_adapter = match entry.scalar_tag {
            Some(Some(tag)) => DynamicReturnAdapter::Tag(tag),
            Some(None) => DynamicReturnAdapter::Nil,
            None => {
                let ret_shape = entry.sig.result.clone();
                let ret_codec = if term::needs_codec_for_return(ret_shape.as_ref()) {
                    match flavor.resolve_codec() {
                        Ok(codec) => Some(codec),
                        Err(e) => return DynamicApplyPlan::Immediate(Err(e)),
                    }
                } else {
                    flavor.into_cached_codec()
                };
                DynamicReturnAdapter::Custom(Box::new(move |reply| {
                    match (ret_shape.as_ref(), reply.as_ref()) {
                        (Some(shape), Some(value)) => {
                            let flavor = match ret_codec {
                                Some(codec) => term::TermFlavor::from_codec(codec),
                                None => term::TermFlavor::from_result_shape(None),
                            };
                            term::value_to_term(value, shape, &flavor)
                        }
                        (None, None) => Ok(term::term_nil()),
                        _ => Err("invalid return value".into()),
                    }
                }))
            }
        };
        DynamicApplyPlan::Call {
            module: dynamic.clone(),
            target_id,
            args: call_args,
            return_adapter,
        }
    });
    let path = path.clone();
    let mut server = None;
    service.set_code_handler(move |operation, args, options, result_shape| {
        if operation == celc_async_mir::builtins::OBSERVER_LISTEN {
            let [Value::U64(port)] = args else {
                return Err("Observer expects a port".into());
            };
            let port =
                u16::try_from(*port).map_err(|_| "Observer port must be between 0 and 65535")?;
            return start_observer(port).map(Value::Text);
        }
        if operation == celc_async_mir::builtins::OBSERVER_STOP {
            if !args.is_empty() {
                return Err("Observer stop does not take arguments".into());
            }
            return stop_observer().map(Value::Bool);
        }
        if server.is_none() {
            let dirs = path.directories(root.as_deref()).map_err(|e| e.0)?;
            let mut roots = dirs.clone();
            if let Some(actual_io_root) = io_root.as_ref().and_then(|p| p.canonicalize().ok()) {
                if actual_io_root.is_dir() && !roots.contains(&actual_io_root) {
                    roots.push(actual_io_root);
                }
            }
            if let Some(sdk_lib) = code_path::sdk_lib_root() {
                if !roots.contains(&sdk_lib) {
                    roots.push(sdk_lib);
                }
            }
            server = Some(Server {
                roots,
                dirs,
                package: package.clone(),
                package_ccm: package_ccm.clone(),
                dynamic_sources: BTreeMap::new(),
                dynamic_ccm: BTreeMap::new(),
                dynamic_filenames: BTreeMap::new(),
                linked: Default::default(),
                images: BTreeMap::new(),
                snapshot: Arc::clone(&snapshot),
            });
        }
        let server = server.as_mut().unwrap();
        server.linked = linked();
        let existing = server.images.len();
        let result = server.request(operation, args, options, result_shape);
        if result.is_ok()
            && (matches!(
                operation,
                "std::code::load_file" | "std::code::load_source" | "std::code::load_binary" | "std::code::atomic_load" | "std::code::atomic_load_files"
            ) || server.images.len() != existing)
        {
            inventory.update(
                server
                    .images
                    .values()
                    .flat_map(|slot| slot.current.dependencies.iter().cloned())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            );
        }
        result
    });
    registration
}
impl Server {
    fn resolve_allowed_dir(&self, raw: &str) -> Option<PathBuf> {
        let path = std::path::Path::new(raw);
        let cand = if path.is_absolute() {
            path.canonicalize().ok()
        } else {
            self.roots
                .iter()
                .find_map(|root| root.join(path).canonicalize().ok().filter(|p| p.is_dir()))
        };
        cand.filter(|p| p.is_dir() && self.roots.iter().any(|root| p.starts_with(root)))
    }
    fn module_key<'a>(&self, name: &'a str) -> Result<&'a str> {
        let local = self.dynamic_sources.contains_key(name)
            || self.dynamic_ccm.contains_key(name)
            || self.package.as_ref().is_some_and(|p| p.contains_key(name))
            || self.package_ccm.as_ref().is_some_and(|p| p.contains_key(name));
        code_path::resolve(name, &self.dirs, local).map_err(|e| e.0)
    }
    fn location(&self, name: &str) -> Result<String> {
        if code_path::is_bundled_key(name) {
            return Ok(format!("builtin:{}", code_path::source_name(name)));
        }
        if let Some(filename) = self.dynamic_filenames.get(name) {
            return Ok(filename.clone());
        }
        if self.dynamic_sources.contains_key(name) {
            return Ok(format!("dynamic:{name}"));
        }
        if self.package.as_ref().is_some_and(|pkg| pkg.contains_key(name))
            || self.package_ccm.as_ref().is_some_and(|pkg| pkg.contains_key(name))
        {
            return Ok(format!("package:{name}"));
        }
        code_path::which(&self.dirs, name)
            .map_err(|e| e.0)?
            .map(|p| p.display().to_string())
            .ok_or_else(|| format!("module not found: {name}"))
    }
    fn check_and_lower_image(
        &self,
        mut ast: celc_parser::Program,
        exports_set: &std::collections::HashSet<String>,
    ) -> Result<(
        Vec<celc_mir::nested::Function>,
        Option<celc_parser::Program>,
        std::collections::HashSet<(String, usize)>,
    )> {
        prune_unreachable_foreign_functions(&mut ast);
        let mut managed_exports = std::collections::HashSet::new();
        let managed = if ast.items.iter().any(|i| {
            matches!(
                i,
                Item::Actor(_)
                    | Item::Function(celc_parser::Function { is_async: true, .. })
            )
        }) || celc_actor::local_actor::uses_operations(&ast, false)
        {
            // A library need not define main. Check it through the managed compiler without starting an Actor.
            let dummy = celc_parser::parse("__cel_code_check() -> {}.")
                .map_err(|_| "invalid module check entry")?;
            ast.items.extend(dummy.items);
            let runtime = crate::Runtime {
                check_only: true,
                ..Default::default()
            };
            crate::asynchronous::check_library(ast.clone(), "__cel_code_check", &runtime)
                .map_err(diagnostics)?;
            // Partition module functions by reachability to async/actor/IO operations so pure
            // synchronous exports (e.g. filename:basename) remain dynamically callable via apply.
            let (sync_prog, non_sync_exports) = extract_sync_subgraph(&ast, exports_set);
            managed_exports = non_sync_exports;
            Some(std::mem::replace(&mut ast, sync_prog))
        } else {
            None
        };
        let (ast, mir) = match crate::prepare(ast, crate::Mode::Program, false)
            .map_err(diagnostics)
            .and_then(|prepared| {
                let mir = celc_mir::nested::lower(&prepared).map_err(|e| e.0)?;
                Ok((prepared, mir))
            }) {
            Ok(pair) => pair,
            Err(_err) if managed.is_some() => {
                // Fallback for mixed modules whose synchronous subgraph contains constructs
                // unsupported by the sync-only lowering: keep module_info reflection callable.
                let full = managed.as_ref().unwrap();
                for item in &full.items {
                    if let Item::Function(f) = item {
                        if exports_set.contains(&f.name)
                            && celc_parser::call_lowering::base_name(&f.name) != "module_info"
                        {
                            managed_exports.insert((
                                celc_parser::call_lowering::base_name(&f.name).to_owned(),
                                f.params.len(),
                            ));
                        }
                    }
                }
                let mut reflection =
                    celc_parser::parse("").map_err(|_| "invalid reflection image")?;
                reflection.types = full.types.clone();
                reflection.items.extend(
                    full.items
                        .iter()
                        .filter(|item| {
                            matches!(item, Item::Function(f)
                                if celc_parser::call_lowering::base_name(&f.name) == "module_info" && f.params.len() <= 1)
                        })
                        .cloned(),
                );
                prune_unreachable_foreign_functions(&mut reflection);
                let prepared =
                    crate::prepare(reflection, crate::Mode::Program, false).map_err(diagnostics)?;
                let mir = celc_mir::nested::lower(&prepared).map_err(|e| e.0)?;
                (prepared, mir)
            }
            Err(err) => return Err(err),
        };
        let _ = ast;
        Ok((mir, managed, managed_exports))
    }
    fn check_only_image(
        &self,
        ast: celc_parser::Program,
        exports_set: std::collections::HashSet<String>,
    ) -> Result<()> {
        self.check_and_lower_image(ast, &exports_set).map(|_| ())
    }
    fn build_image(
        &self,
        ast: celc_parser::Program,
        exports_set: std::collections::HashSet<String>,
        dependencies: Vec<String>,
    ) -> Result<Image> {
        let (mir, managed, managed_exports) = self.check_and_lower_image(ast, &exports_set)?;
        let signatures: HashMap<String, Signature> = mir
            .iter()
            .filter(|f| exports_set.contains(&f.name))
            .map(|f| (f.name.clone(), f.signature.clone()))
            .collect();
        let exports: Vec<String> = signatures
            .iter()
            .map(|(sym, sig)| {
                format!(
                    "{}/{}",
                    celc_parser::call_lowering::base_name(sym),
                    sig.parameters.len()
                )
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let dynamic = if mir.is_empty() {
            None
        } else {
            DynamicModule::compile(mir.clone()).ok()
        };
        let mut atom_exports = HashMap::with_capacity(signatures.len());
        for (sym, sig) in &signatures {
            if let Ok(arity) = u8::try_from(sig.parameters.len()) {
                let base = celc_parser::call_lowering::base_name(sym);
                if let Ok(fn_atom) = AtomId::try_intern(base) {
                    let target_id = dynamic.as_ref().and_then(|d| d.target_id(sym));
                    let scalar_tag = term::scalar_return_tag(sig.result.as_ref());
                    atom_exports.insert(
                        (fn_atom, arity),
                        AtomExport {
                            symbol: sym.clone(),
                            sig: sig.clone(),
                            target_id,
                            scalar_tag,
                        },
                    );
                }
            }
        }
        let executable = Program::new(mir).map_err(|e| e.to_string())?;
        Ok(Image {
            executable,
            dynamic,
            signatures,
            atom_exports,
            exports,
            managed,
            managed_exports,
            dependencies,
        })
    }
    fn merged_sources(&self, extra: Option<(&str, &str)>, exclude: Option<&str>) -> Option<Sources> {
        if self.package.is_none() && self.dynamic_sources.is_empty() && extra.is_none() {
            return None;
        }
        let mut sources = self
            .package
            .as_deref()
            .cloned()
            .unwrap_or_default();
        for k in self.dynamic_ccm.keys() {
            sources.remove(k);
        }
        for (k, v) in &self.dynamic_sources {
            sources.insert(k.clone(), v.clone());
        }
        if let Some(ex) = exclude {
            sources.remove(ex);
        }
        if let Some((name, src)) = extra {
            sources.insert(name.to_owned(), src.to_owned());
        }
        (!sources.is_empty()).then_some(sources)
    }
    fn merged_ccms(
        &self,
        extra: Option<(&str, &[u8])>,
        exclude: Option<&str>,
    ) -> Option<BTreeMap<String, Vec<u8>>> {
        if self.package_ccm.is_none() && self.dynamic_ccm.is_empty() && extra.is_none() {
            return None;
        }
        let mut ccms = self
            .package_ccm
            .as_deref()
            .cloned()
            .unwrap_or_default();
        for k in self.dynamic_sources.keys() {
            ccms.remove(k);
        }
        for (k, v) in &self.dynamic_ccm {
            ccms.insert(k.clone(), v.clone());
        }
        if let Some(ex) = exclude {
            ccms.remove(ex);
        }
        if let Some((name, raw)) = extra {
            ccms.insert(name.to_owned(), raw.to_vec());
        }
        (!ccms.is_empty()).then_some(ccms)
    }
    fn compile(&self, name: &str) -> Result<Image> {
        let overlay = self.merged_sources(None, None);
        let ccms = self.merged_ccms(None, None);
        let (ast, exports, dependencies) =
            code_path::library_with_ccm(&self.dirs, overlay.as_ref(), ccms.as_ref(), name)
                .map_err(|e| e.0)?;
        self.build_image(ast, exports, dependencies)
    }
    fn compile_for_load_file(
        &self,
        name: &str,
    ) -> Result<(Image, bool, Option<Sources>, Option<BTreeMap<String, Vec<u8>>>)> {
        let has_disk = code_path::which(&self.dirs, name)
            .ok()
            .flatten()
            .is_some();
        let exclude = has_disk.then_some(name);
        let overlay = self.merged_sources(None, exclude);
        let ccms = self.merged_ccms(None, exclude);
        let (ast, exports, dependencies) =
            code_path::library_with_ccm(&self.dirs, overlay.as_ref(), ccms.as_ref(), name)
                .map_err(|e| e.0)?;
        let image = self.build_image(ast, exports, dependencies)?;
        Ok((image, has_disk, overlay, ccms))
    }
    fn relink_loaded_dependents(
        &self,
        updated: &BTreeSet<String>,
        staged_sources: Option<&Sources>,
        staged_ccms: Option<&BTreeMap<String, Vec<u8>>>,
        deadline: Option<std::time::Instant>,
    ) -> Result<Vec<(String, Arc<Image>)>> {
        let mut affected: Vec<String> = Vec::new();
        for (mod_name, slot) in &self.images {
            if updated.contains(mod_name) {
                continue;
            }
            if slot
                .current
                .dependencies
                .iter()
                .any(|dep| updated.contains(dep))
            {
                let resolvable = staged_sources.is_some_and(|s| s.contains_key(mod_name))
                    || staged_ccms.is_some_and(|c| c.contains_key(mod_name))
                    || code_path::which(&self.dirs, mod_name)
                        .ok()
                        .flatten()
                        .is_some();
                if resolvable {
                    affected.push(mod_name.clone());
                }
            }
        }
        let mut relinked = Vec::with_capacity(affected.len());
        for dep_mod in affected {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Err("dependent module relink expired".into());
            }
            let (ast, exports, dependencies) =
                code_path::library_with_ccm(&self.dirs, staged_sources, staged_ccms, &dep_mod)
                    .map_err(|e| e.0)?;
            let image = self.build_image(ast, exports, dependencies)?;
            relinked.push((dep_mod, Arc::new(image)));
        }
        Ok(relinked)
    }
    fn compile_source(&self, name: &str, source: &str) -> Result<Image> {
        if name.is_empty() || code_path::is_bundled_key(name) {
            return Err(format!("invalid or reserved module name: {name}"));
        }
        let overlay = self.merged_sources(Some((name, source)), None).unwrap();
        let ccms = self.merged_ccms(None, Some(name));
        let (ast, exports, dependencies) =
            code_path::library_with_ccm(&self.dirs, Some(&overlay), ccms.as_ref(), name)
                .map_err(|e| e.0)?;
        self.build_image(ast, exports, dependencies)
    }
    fn compile_binary(&self, name: &str, ccm: &[u8]) -> Result<Image> {
        if name.is_empty() || code_path::is_bundled_key(name) {
            return Err(format!("invalid or reserved module name: {name}"));
        }
        celc_parser::ccm_codec::decode_ccm2(ccm, Some(name))?;
        let overlay = self.merged_sources(None, Some(name));
        let ccms = self.merged_ccms(Some((name, ccm)), None);
        let (ast, exports, dependencies) =
            code_path::library_with_ccm(&self.dirs, overlay.as_ref(), ccms.as_ref(), name)
                .map_err(|e| e.0)?;
        self.build_image(ast, exports, dependencies)
    }
    fn publish_image(&mut self, name: &str, image: Image) {
        self.publish_images_atomic(vec![(name.to_owned(), Arc::new(image))]);
    }
    fn publish_images_atomic(&mut self, batch: Vec<(String, Arc<Image>)>) {
        if batch.is_empty() {
            return;
        }
        let mut updates: Vec<(AtomId, Arc<Image>)> = Vec::with_capacity(batch.len() * 2);
        for (name, next) in &batch {
            if let Ok(mod_atom) = AtomId::try_intern(name.as_str()) {
                updates.push((mod_atom, Arc::clone(next)));
            }
            for &alias in code_path::aliases(name.as_str()) {
                if self.module_key(alias).ok() != Some(name.as_str()) {
                    continue;
                }
                if let Ok(alias_atom) = AtomId::try_intern(alias) {
                    updates.push((alias_atom, Arc::clone(next)));
                }
            }
        }
        if let Ok(mut guard) = self.snapshot.write() {
            for (atom, next) in updates {
                guard.insert(atom, next);
            }
        }
        for (name, next) in batch {
            match self.images.get_mut(&name) {
                Some(slot) => {
                    slot.old = Some(Arc::clone(&slot.current));
                    slot.current = next;
                    slot.generation = slot.generation.saturating_add(1);
                }
                None => {
                    self.images.insert(
                        name,
                        ModuleSlot {
                            current: next,
                            old: None,
                            generation: 1,
                        },
                    );
                }
            }
        }
    }
    fn build_effective_compile_dirs(
        &self,
        filename: &str,
        include_elems: &[Value],
    ) -> Result<Vec<PathBuf>> {
        let mut effective_dirs: Vec<PathBuf> = Vec::new();
        for item in include_elems {
            let Value::Text(inc) = item else {
                return Err("include_dirs expects Vec<String>".into());
            };
            let resolved = self.resolve_allowed_dir(inc).ok_or_else(|| {
                format!("include directory is outside the configured code roots or missing: {inc}")
            })?;
            if !effective_dirs.contains(&resolved) {
                effective_dirs.push(resolved);
            }
        }
        if !filename.is_empty() {
            if let Some(parent_str) = std::path::Path::new(filename)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .and_then(|p| p.to_str())
            {
                if let Some(parent_dir) = self.resolve_allowed_dir(parent_str) {
                    if !effective_dirs.contains(&parent_dir) {
                        effective_dirs.push(parent_dir);
                    }
                }
            }
        }
        for d in &self.dirs {
            if !effective_dirs.contains(d) {
                effective_dirs.push(d.clone());
            }
        }
        Ok(effective_dirs)
    }
    fn eval_snippet(&self, source: &str, options: owned_async::Options) -> Result<Value> {
        if options
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err("eval cancelled".into());
        }
        if options
            .deadline
            .is_some_and(|d| std::time::Instant::now() >= d)
        {
            return Err("eval deadline exceeded".into());
        }
        crate::check_source(source).map_err(diagnostics)?;
        let wrapped = format!("{}{source}\n.", crate::SNIPPET_PREFIX);
        let offset = crate::SNIPPET_PREFIX.len();
        let context = celc_parser::SourceContext {
            file: "<eval>",
            synthetic_prefix_bytes: offset,
            snippet: true,
        };
        let (ast, _) = celc_parser::parse_source(&wrapped, context, &[], &Default::default())
            .map_err(|errors| {
                errors
                    .into_iter()
                    .map(|e| format!("E_PARSE: {}", e.message))
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
        if ast.items.iter().any(|item| {
            matches!(
                item,
                Item::Actor(_) | Item::Function(celc_parser::Function { is_async: true, .. })
            )
        }) || celc_actor::local_actor::uses_operations(&ast, false)
        {
            return Err("eval supports pure synchronous expressions only".into());
        }
        let (ast, _) = celc_project::link_standard_snippet(ast).map_err(|e| e.0)?;
        let ast = crate::prepare(ast, crate::Mode::Snippet, false).map_err(diagnostics)?;
        let functions = celc_mir::nested::lower(&ast).map_err(|e| e.0)?;
        let result_shape = functions
            .iter()
            .find(|f| f.name == crate::SNIPPET_ENTRY)
            .and_then(|f| f.signature.result.clone());
        let program = Program::new(functions).map_err(|e| e.to_string())?;
        let outcome = program.run(
            crate::SNIPPET_ENTRY,
            &[],
            crate::Options {
                max_depth: options.max_depth,
                max_memory_bytes: options.max_memory_bytes,
                max_output_bytes: options.max_output_bytes,
                cancel: options.cancel,
                deadline: options.deadline,
            },
        );
        if let Some(error) = outcome.error {
            return Err(error.to_string());
        }
        match (result_shape.as_ref(), outcome.reply.as_ref()) {
            (Some(shape), Some(value)) => crate::cli::json_result(shape, value).map(Value::Text),
            (None, None) => Ok(Value::Text("null".into())),
            _ => Err("invalid eval return value".into()),
        }
    }
    fn request(
        &mut self,
        op: &str,
        args: &[Value],
        options: owned_async::Options,
        result_shape: Option<&ValueShape>,
    ) -> Result<Value> {
        if op == "std::code::apply" {
            if let [Value::Atom(module_atom)] = args {
                let name = self.module_key(module_atom.as_str())?;
                if !self.images.contains_key(name) {
                    let image = self.compile(name)?;
                    if options
                        .deadline
                        .is_some_and(|d| std::time::Instant::now() >= d)
                    {
                        return Err("module load expired".into());
                    }
                    self.publish_image(name, image);
                }
                return Ok(Value::Bool(true));
            }
            let [Value::Atom(module_atom), Value::Atom(fn_atom), Value::Vector { elements, .. }] =
                args
            else {
                return Err(
                    "apply expects (module: atom, function: atom, arguments: Vec<Term>)".into(),
                );
            };
            let name = self.module_key(module_atom.as_str())?;
            if !self.images.contains_key(name) {
                let image = self.compile(name)?;
                if options
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err("module load expired".into());
                }
                self.publish_image(name, image);
            }
            let image = Arc::clone(&self.images[name].current);
            return apply_image(&image, *fn_atom, elements, options, result_shape);
        }
        if op == "std::code::eval" {
            let [Value::Text(source)] = args else {
                return Err("eval expects source string".into());
            };
            return self.eval_snippet(source, options);
        }
        if op == "std::code::compile_source" {
            let [
                Value::Text(module_hint),
                Value::Text(filename),
                Value::Text(source),
                Value::Vector {
                    elements: include_elems,
                    ..
                },
                Value::U64(flags),
            ] = args
            else {
                return Err(
                    "compile_source expects (module, filename, source, include_dirs, flags)".into(),
                );
            };
            let effective_dirs = self.build_effective_compile_dirs(filename, include_elems)?;
            let compile_opts = celc_project::bundle::CompileOptions {
                force: true,
                deterministic: (*flags & 1) != 0,
                debug_info: (*flags & 2) != 0,
                strip_debug: (*flags & 4) != 0,
                embed_source: (*flags & 8) != 0,
                keep_private_names: (*flags & 16) != 0,
                emit_symbol_map: false,
            };
            let root_hint = self
                .roots
                .first()
                .map(PathBuf::as_path)
                .unwrap_or_else(|| std::path::Path::new("."));
            let overlay_sources = self.merged_sources(None, None);
            let overlay_ccms = self.merged_ccms(None, None);
            let (mod_name, ccm_bytes) = celc_project::bundle::compile_single_module_ccm(
                module_hint,
                root_hint,
                std::path::Path::new(filename),
                source,
                &effective_dirs,
                overlay_sources.as_ref(),
                overlay_ccms.as_ref(),
                &compile_opts,
                |ast, exports, _deps| self.check_only_image(ast, exports),
            )?;
            if options
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
            {
                return Err("module compile expired".into());
            }
            return Ok(Value::Record(vec![
                Value::Text(mod_name),
                Value::Bytes(ccm_bytes.into()),
            ]));
        }
        if op == "std::code::compile_files" {
            let [Value::Vector { elements, .. }] = args else {
                return Err("compile_files expects Vec<{String, String, String, Vec<String>, u64}>".into());
            };
            if elements.is_empty() {
                return Ok(Value::Vector {
                    capacity: 0,
                    elements: Vec::new().into(),
                });
            }
            let root_hint = self
                .roots
                .first()
                .map(PathBuf::as_path)
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut staged_sources = self.merged_sources(None, None).unwrap_or_default();
            let mut staged_ccms = self.merged_ccms(None, None).unwrap_or_default();
            let mut results: Vec<Value> = Vec::with_capacity(elements.len());
            for entry in elements.iter() {
                if options
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err("batch module compile expired".into());
                }
                let Value::Record(fields) = entry else {
                    return Err("compile_files entry must be a 5-tuple".into());
                };
                let [
                    Value::Text(module_hint),
                    Value::Text(filename),
                    Value::Text(source),
                    Value::Vector {
                        elements: include_elems,
                        ..
                    },
                    Value::U64(flags),
                ] = fields.as_slice()
                else {
                    return Err("compile_files entry signature mismatch".into());
                };
                let effective_dirs = self.build_effective_compile_dirs(filename, include_elems)?;
                let compile_opts = celc_project::bundle::CompileOptions {
                    force: true,
                    deterministic: (*flags & 1) != 0,
                    debug_info: (*flags & 2) != 0,
                    strip_debug: (*flags & 4) != 0,
                    embed_source: (*flags & 8) != 0,
                    keep_private_names: (*flags & 16) != 0,
                    emit_symbol_map: false,
                };
                let src_ref = (!staged_sources.is_empty()).then_some(&staged_sources);
                let ccm_ref = (!staged_ccms.is_empty()).then_some(&staged_ccms);
                let (mod_name, ccm_bytes) = celc_project::bundle::compile_single_module_ccm(
                    module_hint,
                    root_hint,
                    std::path::Path::new(filename),
                    source,
                    &effective_dirs,
                    src_ref,
                    ccm_ref,
                    &compile_opts,
                    |ast, exports, _deps| self.check_only_image(ast, exports),
                )?;
                staged_sources.remove(&mod_name);
                staged_ccms.insert(mod_name.clone(), ccm_bytes.clone());
                results.push(Value::Record(vec![
                    Value::Text(mod_name),
                    Value::Bytes(ccm_bytes.into()),
                ]));
            }
            return Ok(Value::Vector {
                capacity: results.len(),
                elements: results.into(),
            });
        }
        if op == "std::code::atomic_load" {
            let [Value::Vector { elements, .. }] = args else {
                return Err("atomic_load expects Vec<{String, String, Binary}>".into());
            };
            if elements.is_empty() {
                return Ok(strings(std::iter::empty()));
            }
            let mut specs: Vec<(String, String, Vec<u8>)> = Vec::with_capacity(elements.len());
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for item in elements.iter() {
                let Value::Record(fields) = item else {
                    return Err("atomic_load item must be {module, filename, ccm}".into());
                };
                let [Value::Text(raw_mod), Value::Text(filename), Value::Bytes(ccm)] =
                    fields.as_slice()
                else {
                    return Err("atomic_load item must be {String, String, Binary}".into());
                };
                let resolved = code_path::resolve(raw_mod, &[], true)
                    .map_err(|e| e.0)?
                    .to_owned();
                if resolved.is_empty() || code_path::is_bundled_key(&resolved) {
                    return Err(format!("invalid or reserved module name: {resolved}"));
                }
                if !seen.insert(resolved.clone()) {
                    return Err(format!("duplicate module in atomic_load batch: {resolved}"));
                }
                celc_parser::ccm_codec::decode_ccm2(ccm, Some(&resolved))?;
                let recorded = if filename.is_empty() {
                    format!("binary:{resolved}")
                } else {
                    filename.clone()
                };
                specs.push((resolved, recorded, ccm.to_vec()));
            }
            let mut staged_sources = self.merged_sources(None, None).unwrap_or_default();
            let mut staged_ccms = self.merged_ccms(None, None).unwrap_or_default();
            for (name, _, ccm) in &specs {
                staged_sources.remove(name);
                staged_ccms.insert(name.clone(), ccm.clone());
            }
            let src_ref = (!staged_sources.is_empty()).then_some(&staged_sources);
            let mut prepared_images: Vec<(String, Arc<Image>)> = Vec::with_capacity(specs.len());
            for (name, _, _) in &specs {
                if options
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err("atomic module load expired".into());
                }
                let (ast, exports, dependencies) = code_path::library_with_ccm(
                    &self.dirs,
                    src_ref,
                    Some(&staged_ccms),
                    name,
                )
                .map_err(|e| e.0)?;
                let image = self.build_image(ast, exports, dependencies)?;
                prepared_images.push((name.clone(), Arc::new(image)));
            }
            let relinked =
                self.relink_loaded_dependents(&seen, src_ref, Some(&staged_ccms), options.deadline)?;
            prepared_images.extend(relinked);
            let mut loaded_names: Vec<String> = Vec::with_capacity(specs.len());
            for (name, recorded, ccm) in specs {
                self.dynamic_sources.remove(&name);
                self.dynamic_ccm.insert(name.clone(), ccm);
                self.dynamic_filenames.insert(name.clone(), recorded);
                loaded_names.push(name);
            }
            self.publish_images_atomic(prepared_images);
            return Ok(strings(loaded_names.into_iter()));
        }
        if op == "std::code::atomic_load_files" {
            let [Value::Vector { elements, .. }] = args else {
                return Err("atomic_load_files expects Vec<String>".into());
            };
            if elements.is_empty() {
                return Ok(strings(std::iter::empty()));
            }
            let mut names: Vec<(String, bool)> = Vec::with_capacity(elements.len());
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for item in elements.iter() {
                let Value::Text(raw_mod) = item else {
                    return Err("atomic_load_files expects Vec<String>".into());
                };
                let resolved = self.module_key(raw_mod)?.to_owned();
                if resolved.is_empty() || code_path::is_bundled_key(&resolved) {
                    return Err(format!("invalid or reserved module name: {resolved}"));
                }
                if !seen.insert(resolved.clone()) {
                    return Err(format!(
                        "duplicate module in atomic_load_files batch: {resolved}"
                    ));
                }
                let has_disk = code_path::which(&self.dirs, &resolved)
                    .ok()
                    .flatten()
                    .is_some();
                names.push((resolved, has_disk));
            }
            let mut staged_sources = self.merged_sources(None, None).unwrap_or_default();
            let mut staged_ccms = self.merged_ccms(None, None).unwrap_or_default();
            for (name, has_disk) in &names {
                if *has_disk {
                    staged_sources.remove(name);
                    staged_ccms.remove(name);
                }
            }
            let src_ref = (!staged_sources.is_empty()).then_some(&staged_sources);
            let ccm_ref = (!staged_ccms.is_empty()).then_some(&staged_ccms);
            let mut prepared_images: Vec<(String, Arc<Image>)> = Vec::with_capacity(names.len());
            for (name, _) in &names {
                if options
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err("atomic module load expired".into());
                }
                let (ast, exports, dependencies) =
                    code_path::library_with_ccm(&self.dirs, src_ref, ccm_ref, name)
                        .map_err(|e| e.0)?;
                let image = self.build_image(ast, exports, dependencies)?;
                prepared_images.push((name.clone(), Arc::new(image)));
            }
            let relinked =
                self.relink_loaded_dependents(&seen, src_ref, ccm_ref, options.deadline)?;
            prepared_images.extend(relinked);
            let mut loaded_names: Vec<String> = Vec::with_capacity(names.len());
            for (name, has_disk) in names {
                if has_disk {
                    self.dynamic_sources.remove(&name);
                    self.dynamic_ccm.remove(&name);
                    self.dynamic_filenames.remove(&name);
                }
                loaded_names.push(code_path::source_name(&name).to_owned());
            }
            self.publish_images_atomic(prepared_images);
            return Ok(strings(loaded_names.into_iter()));
        }
        if matches!(
            op,
            "std::code::add_patha" | "std::code::add_pathz" | "std::code::del_path"
        ) {
            let [Value::Text(path)] = args else {
                return Err("expected directory".into());
            };
            let dir = self
                .resolve_allowed_dir(path)
                .ok_or("directory is outside the configured code roots or missing")?;
            let before = self.dirs.len();
            self.dirs.retain(|p| p != &dir);
            match op {
                "std::code::add_patha" => self.dirs.insert(0, dir),
                "std::code::add_pathz" => self.dirs.push(dir),
                _ => return Ok(Value::Bool(before != self.dirs.len())),
            }
            return Ok(Value::Bool(true));
        }
        if op == "std::code::get_path" {
            return Ok(strings(self.dirs.iter().map(|p| p.display().to_string())));
        }
        if op == "std::code::all_loaded" {
            let names = self
                .linked
                .iter()
                .chain(
                    self.images
                        .values()
                        .flat_map(|slot| &slot.current.dependencies),
                )
                .map(String::as_str)
                .collect::<BTreeSet<_>>();
            let public = names.iter().map(|key| code_path::display_name(key, |s| names.contains(s)))
                .collect::<BTreeSet<_>>();
            return Ok(strings(public.into_iter().map(str::to_owned)));
        }
        let Some(Value::Text(module)) = args.first() else {
            return Err("expected module name".into());
        };
        let name = if matches!(op, "std::code::load_source" | "std::code::load_binary") {
            code_path::resolve(module, &[], true).map_err(|e| e.0)?.to_owned()
        } else {
            self.module_key(module)?.to_owned()
        };
        let name = name.as_str();
        match op {
            "std::code::which" => return self.location(name).map(Value::Text),
            "std::code::is_loaded" => {
                return Ok(Value::Bool(
                    self.linked.iter().any(|s| s == name)
                        || self
                            .images
                            .values()
                            .any(|slot| slot.current.dependencies.iter().any(|s| s == name)),
                ))
            }
            "std::code::function_exported" => {
                let [_, Value::Text(function), Value::U64(arity)] = args else {
                    return Err("function_exported expects module, function and arity".into());
                };
                let arity = usize::try_from(*arity).unwrap_or(usize::MAX);
                if !self.images.contains_key(name)
                    && (self.linked.iter().any(|s| s == name)
                        || self
                            .images
                            .values()
                            .any(|slot| slot.current.dependencies.iter().any(|s| s == name)))
                {
                    if let Ok(image) = self.compile(name) {
                        self.publish_image(name, image);
                    }
                }
                let found = self.images.get(name).is_some_and(|slot| {
                    slot.current.resolve_symbol(function, arity).is_some()
                        || slot
                            .current
                            .managed_exports
                            .contains(&(function.clone(), arity))
                });
                return Ok(Value::Bool(found));
            }
            "std::code::exports" => {
                if !self.images.contains_key(name)
                    && (self.linked.iter().any(|s| s == name)
                        || self
                            .images
                            .values()
                            .any(|slot| slot.current.dependencies.iter().any(|s| s == name)))
                {
                    if let Ok(image) = self.compile(name) {
                        self.publish_image(name, image);
                    }
                }
                let Some(slot) = self.images.get(name) else {
                    return Err(format!("module not loaded: {name}"));
                };
                let mut all: BTreeSet<String> = slot.current.exports.iter().cloned().collect();
                for (fname, arity) in &slot.current.managed_exports {
                    all.insert(format!("{fname}/{arity}"));
                }
                return Ok(strings(all.into_iter()));
            }
            "std::code::soft_purge" => {
                let Some(slot) = self.images.get_mut(name) else {
                    return Ok(Value::Bool(true));
                };
                if let Some(old) = slot.old.as_ref() {
                    if Image::is_in_use(old) {
                        return Ok(Value::Bool(false));
                    }
                    slot.old = None;
                }
                return Ok(Value::Bool(true));
            }
            "std::code::load_source" => {
                let [_, Value::Text(source)] = args else {
                    return Err("load_source expects module name and source string".into());
                };
                let image = self.compile_source(name, source)?;
                let overlay = self.merged_sources(Some((name, source)), None);
                let ccms = self.merged_ccms(None, Some(name));
                let updated = BTreeSet::from([name.to_owned()]);
                let mut batch = vec![(name.to_owned(), Arc::new(image))];
                batch.extend(self.relink_loaded_dependents(
                    &updated,
                    overlay.as_ref(),
                    ccms.as_ref(),
                    options.deadline,
                )?);
                if options
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err("module load expired".into());
                }
                self.dynamic_ccm.remove(name);
                self.dynamic_filenames.remove(name);
                self.dynamic_sources.insert(name.to_owned(), source.clone());
                self.publish_images_atomic(batch);
                return Ok(Value::Text(name.to_owned()));
            }
            "std::code::load_binary" => {
                let [_, Value::Text(filename), Value::Bytes(ccm)] = args else {
                    return Err(
                        "load_binary expects (module: String, filename: String, ccm: Binary)"
                            .into(),
                    );
                };
                let image = self.compile_binary(name, ccm)?;
                let overlay = self.merged_sources(None, Some(name));
                let ccms = self.merged_ccms(Some((name, ccm)), None);
                let updated = BTreeSet::from([name.to_owned()]);
                let mut batch = vec![(name.to_owned(), Arc::new(image))];
                batch.extend(self.relink_loaded_dependents(
                    &updated,
                    overlay.as_ref(),
                    ccms.as_ref(),
                    options.deadline,
                )?);
                if options
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err("module load expired".into());
                }
                self.dynamic_sources.remove(name);
                self.dynamic_ccm.insert(name.to_owned(), ccm.to_vec());
                let recorded = if filename.is_empty() {
                    format!("binary:{name}")
                } else {
                    filename.clone()
                };
                self.dynamic_filenames.insert(name.to_owned(), recorded);
                self.publish_images_atomic(batch);
                return Ok(Value::Text(name.to_owned()));
            }
            "std::code::ensure_loaded"
                if self.linked.iter().any(|s| s == name)
                    || self
                        .images
                        .values()
                        .any(|slot| slot.current.dependencies.iter().any(|s| s == name)) =>
            {
                return Ok(Value::Text(code_path::source_name(name).to_owned()))
            }
            "std::code::ensure_loaded" | "std::code::load_file" => {}
            _ => return Err("unknown code operation".into()),
        }
        if op == "std::code::load_file" {
            let (image, from_disk, overlay, ccms) = self.compile_for_load_file(name)?;
            let updated = BTreeSet::from([name.to_owned()]);
            let mut batch = vec![(name.to_owned(), Arc::new(image))];
            batch.extend(self.relink_loaded_dependents(
                &updated,
                overlay.as_ref(),
                ccms.as_ref(),
                options.deadline,
            )?);
            if options
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
            {
                return Err("module load expired".into());
            }
            if from_disk {
                self.dynamic_sources.remove(name);
                self.dynamic_ccm.remove(name);
                self.dynamic_filenames.remove(name);
            }
            self.publish_images_atomic(batch);
        } else if !self.images.contains_key(name) {
            let image = self.compile(name)?;
            if options
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
            {
                return Err("module load expired".into());
            }
            self.publish_image(name, image);
        }
        Ok(Value::Text(code_path::source_name(name).to_owned()))
    }
}
