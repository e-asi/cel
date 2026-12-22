//! Immutable, bounded module graphs for Shell sessions.
//!
//! Loading reads and links a complete graph without requiring `main`. Linking
//! Shell definitions afterward uses only this snapshot, including after files
//! on disk change. The caller checks the complete candidate's types, effects,
//! ownership and retained value shapes before publishing a replacement.
use std::sync::Arc;
use super::*;

const SHELL_MODULE: &str = "<shell>";
const SHELL_ENTRY: &str = "__cel_shell_entry";

fn collect_type_names(ty: &Type, out: &mut HashSet<String>) {
    out.insert(ty.name.clone());
    for arg in &ty.arguments { collect_type_names(arg, out); }
}
fn collect_pattern_names(pat: &celc_parser::Pattern, out: &mut HashSet<String>) {
    if let celc_parser::Pattern::Variant { name, .. } = pat {
        out.insert(name.clone());
        if let Some((prefix, _)) = name.rsplit_once("::") {
            out.insert(prefix.to_owned());
        }
    }
}
fn collect_expr_all_refs(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Variable(name) => {
            out.insert(name.clone());
            if let Some((prefix, _)) = name.rsplit_once("::") {
                out.insert(prefix.to_owned());
            }
        }
        Expr::Call { callee, arguments } => {
            collect_expr_all_refs(callee, out);
            for a in arguments { collect_expr_all_refs(a, out); }
        }
        Expr::Unary { operand, .. } => collect_expr_all_refs(operand, out),
        Expr::Binary { left, right, .. } => {
            collect_expr_all_refs(left, out);
            collect_expr_all_refs(right, out);
        }
        Expr::Field { base, .. } => collect_expr_all_refs(base, out),
        Expr::Record { name, fields } => {
            out.insert(name.clone());
            for (_, v) in fields { collect_expr_all_refs(v, out); }
        }
        Expr::Array(vals) => { out.insert("List".into()); for v in vals { collect_expr_all_refs(v, out); } }
        Expr::Group(v) => collect_expr_all_refs(v, out),
        Expr::Typed { ty, expression } => {
            collect_type_names(ty, out);
            collect_expr_all_refs(expression, out);
        }
        Expr::Index { base, index } => {
            collect_expr_all_refs(base, out);
            collect_expr_all_refs(index, out);
        }
        Expr::Slice { base, start, end } => {
            collect_expr_all_refs(base, out);
            if let Some(s) = start { collect_expr_all_refs(s, out); }
            if let Some(e) = end { collect_expr_all_refs(e, out); }
        }
        Expr::Case { scrutinee, arms } => {
            collect_expr_all_refs(scrutinee, out);
            for arm in arms {
                collect_pattern_names(&arm.pattern, out);
                collect_stmts_all_refs(&arm.body, out);
            }
        }
        Expr::MapLiteral(entries) => {
            for (k, v) in entries { collect_expr_all_refs(k, out); collect_expr_all_refs(v, out); }
        }
        Expr::BinaryLiteral(elems) => { for e in elems { collect_expr_all_refs(e, out); } }
        Expr::Comprehension { output, qualifiers, .. } => {
            match output {
                celc_parser::ComprehensionOutput::List(e) => { out.insert("List".into()); collect_expr_all_refs(e, out); }
                celc_parser::ComprehensionOutput::Map { key, value } => {
                    collect_expr_all_refs(key, out);
                    collect_expr_all_refs(value, out);
                }
                celc_parser::ComprehensionOutput::Binary(elems) => {
                    for e in elems { collect_expr_all_refs(e, out); }
                }
            }
            for q in qualifiers {
                match q {
                    celc_parser::Qualifier::Generate { iterable, .. }
                    | celc_parser::Qualifier::MapGenerate { iterable, .. }
                    | celc_parser::Qualifier::BinaryGenerate { iterable, .. } => {
                        collect_expr_all_refs(iterable, out);
                    }
                    celc_parser::Qualifier::Filter(e) => collect_expr_all_refs(e, out),
                }
            }
        }
        _ => {}
    }
}
fn collect_stmts_all_refs(stmts: &[Statement], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Statement::Let { ty, value, .. } => {
                if let Some(t) = ty { collect_type_names(t, out); }
                collect_expr_all_refs(value, out);
            }
            Statement::Return(Some(v)) | Statement::Expr(v) => collect_expr_all_refs(v, out),
            Statement::Block(inner) => collect_stmts_all_refs(inner, out),
            Statement::If { condition, then_body, else_body } => {
                collect_expr_all_refs(condition, out);
                collect_stmts_all_refs(then_body, out);
                collect_stmts_all_refs(else_body, out);
            }
            Statement::While { condition, body } => {
                collect_expr_all_refs(condition, out);
                collect_stmts_all_refs(body, out);
            }
            Statement::For { iterable, body, .. } => {
                collect_expr_all_refs(iterable, out);
                collect_stmts_all_refs(body, out);
            }
            Statement::Match { scrutinee, arms } => {
                collect_expr_all_refs(scrutinee, out);
                for arm in arms {
                    collect_pattern_names(&arm.pattern, out);
                        collect_stmts_all_refs(&arm.body, out);
                }
            }
            _ => {}
        }
    }
}


fn shell_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters.next().is_some_and(|character| character == '_' || character.is_alphabetic()) &&
        characters.all(|character| character == '_' || character.is_alphabetic() || character.is_numeric())
}

/// An owned module graph. Transitive dependencies remain private to their
/// importers; only `imports()` participate in Shell name resolution.
fn collect_bound_names(bound: &str, out: &mut HashSet<String>) {
    for part in bound.split('+') {
        let name = part.trim().split('<').next().unwrap_or("").trim();
        if !name.is_empty() {
            out.insert(name.to_owned());
        }
    }
}

#[derive(Clone)]
pub struct Snapshot {
    root: PathBuf,
    imports: Vec<String>,
    source_bytes: usize,
    exported_macros: celc_parser::MacroDefinitions,
    module_names: Vec<String>,
    loaded_set: HashSet<String>,
    symbols: HashSet<String>,
    functions: Exports,
    types: TypeExports,
    linked_types: Vec<Arc<TypeDecl>>,
    linked_items: Vec<Arc<Item>>,
    linked_traits: Vec<Arc<celc_parser::TraitDecl>>,
    linked_impls: Vec<Arc<celc_parser::ImplDecl>>,
    linked_spans: HashMap<String, Arc<celc_parser::FunctionSpans>>,
    imported_aliases: Vec<TypeAlias>,
    linked_item_index: HashMap<String, usize>,
    linked_item_refs: Vec<Vec<usize>>,
    linked_item_type_refs: Vec<Vec<usize>>,
    linked_base_roots: Vec<usize>,
    linked_list_helpers: Vec<usize>,
    linked_type_index: HashMap<String, usize>,
    linked_type_refs: Vec<Vec<usize>>,
    linked_base_type_roots: Vec<usize>,
    linked_trait_index: HashMap<String, usize>,
    linked_trait_item_refs: Vec<Vec<usize>>,
    linked_trait_type_refs: Vec<Vec<usize>>,
    linked_trait_trait_refs: Vec<Vec<usize>>,
    linked_item_trait_refs: Vec<Vec<usize>>,
    linked_impl_item_refs: Vec<Vec<usize>>,
    linked_impl_type_refs: Vec<Vec<usize>>,
    linked_impl_trait: Vec<Option<usize>>,
    linked_type_impls: Vec<Vec<usize>>,
    linked_trait_impls: Vec<Vec<usize>>,
    linked_method_impls: HashMap<String, Vec<usize>>,
    external_nominal: HashMap<String, usize>,
    trusted_types: HashMap<String, TypeExport>,
    display_types: HashMap<String, String>,
}

struct SnapshotLoader<'a> {
    directories: &'a [PathBuf],
    validate_source: &'a dyn Fn(&str) -> std::result::Result<(), String>,
    visiting: HashSet<String>,
    loaded: HashSet<String>,
    exported_macros: celc_parser::MacroDefinitions,
    modules: Vec<Module>,
    source_bytes: usize,
}

impl<'a> SnapshotLoader<'a> {
    fn new(directories: &'a [PathBuf], validate_source: &'a dyn Fn(&str) -> std::result::Result<(), String>,
           previous: Option<&Snapshot>) -> Self {
        Self {
            directories,
            validate_source,
            visiting: HashSet::new(),
            loaded: previous.map(|s| s.loaded_set.clone()).unwrap_or_default(),
            modules: Vec::new(),
            exported_macros: previous.map(|s| s.exported_macros.clone()).unwrap_or_default(),
            source_bytes: previous.map_or(0, |s| s.source_bytes),
        }
    }

    fn parse_module(&mut self, module: &str, source: &str, target: &Path) -> Result<(Program, celc_parser::MacroDefinitions)> {
        self.visiting.insert(module.into());
        for owner in discovery::scan_macro_module_refs(source) {
            let owner=code_path::resolve(&owner,self.directories,false)?;
            if owner != module && (is_standard_module(owner) || code_path::which(self.directories,owner)?.is_some()) {
                self.visit(owner)?;
            }
        }
        celc_parser::parse_module_file_with_macros(source,target,&self.exported_macros).map_err(|errors| Error(errors.into_iter()
            .map(|error| format!("{module}:{}..{}: {}", error.span.start, error.span.end, error.message))
            .collect::<Vec<_>>().join("\n")))
    }

    fn visit(&mut self, module: &str) -> Result<()> {
        if self.loaded.contains(module) { return Ok(()); }
        if self.visiting.contains(module) {
            return fail(format!("cyclic .cer import detected at {module}"));
        }
        let is_bundled = is_standard_module(module);
        let mut compiled = false;
        let mut artifact_info: Option<String> = None;
        let (mut program, macros) = if let Some(decoded) = standard_module_decoded(module) {
            self.visiting.insert(module.into());
            (decoded.program.clone(), decoded.sign.exported_macros.clone())
        } else {
            let mut target = code_path::which(self.directories, module)?
                .ok_or_else(|| Error(format!("cannot stat module {module}: not found on code path")))?;
            compiled = target.extension().is_some_and(|ext| ext == "ccm" || ext == "ucm");
            match code_path::read_loaded_module(&target, module, u64::MAX, self.directories)? {
                code_path::LoadedDiskModule::Precompiled(decoded) => {
                    self.visiting.insert(module.into());
                    self.source_bytes += 256;
                    if !decoded.sign.artifact_info_json.is_empty() {
                        artifact_info = Some(decoded.sign.artifact_info_json);
                    }
                    (decoded.program, decoded.sign.exported_macros)
                }
                code_path::LoadedDiskModule::Source { source, artifact_info: info } => {
                    artifact_info = info;
                    if compiled { target.set_extension("cer"); }
                    self.source_bytes += source.len();
                    (self.validate_source)(&source)
                        .map_err(|error| Error(format!("module {module}: {error}")))?;
                    self.parse_module(module, &source, &target)?
                }
            }
        };
        let bundled_alias = is_bundled
            && program.module.as_deref().and_then(canonical_standard_name) == Some(module);
        if program.module.as_deref() != Some(module) && !bundled_alias && !(compiled && program.module.is_none()) {
            return fail(format!("module declaration does not match path: expected {module}, found {:?}", program.module));
        }
        resolve_standard_imports(&mut program, self.directories, is_bundled)?;
        for name in discovery::referenced_modules(&program) {
            if is_bundled && canonical_standard_name(&name).is_some() { continue; }
            if valid_module(&name) && name != module && !program.imports.contains(&name) && code_path::which(self.directories, &name)?.is_some() {
                program.imports.push(name);
            }
        }
        self.exported_macros.import_exported(module, &macros);
        for dependency in &program.imports {
            if dependency == module { return fail("module cannot import itself"); }
            self.visit(dependency)?;
        }
        self.visiting.remove(module);
        self.loaded.insert(module.into());
        if module == "std.term" || program.imports.iter().any(|m| m == "std.term") {
            module_info::attach(module, &mut program, artifact_info.as_deref())?;
        } else {
            let _ = module_info::validate(module, &program, artifact_info.as_deref())?;
        }
        self.modules.push(Module { name: module.into(), program, artifact_info: None, module_info_attached: false });
        Ok(())
    }
}

/// Inspect on-disk exports without linking a graph or updating a live session.
/// For `CCM2` modules, reads the `SIGN` summary in O(1) without decoding `TMIR`.
pub fn module_exports(directories: &[PathBuf], module: &str, limit: u64) -> Result<Vec<String>> {
    let Some(path) = code_path::which(directories, module)? else { return Ok(Vec::new()); };
    let compiled = path.extension().is_some_and(|ext| ext == "ucm" || ext == "ccm");
    if compiled {
        if let Ok(raw) = std::fs::read(&path) {
            if celc_parser::ccm_codec::is_ccm2_bytes(&raw) {
                let (_, sign) = celc_parser::ccm_codec::peek_ccm2_summary(&raw, Some(module))
                    .map_err(Error)?;
                let mut names: Vec<String> = sign.exports.into_iter().map(|(n, _, _)| n).collect();
                names.sort_unstable();
                names.dedup();
                return Ok(names);
            }
        }
    }
    match code_path::read_loaded_module(&path, module, limit, directories)? {
        code_path::LoadedDiskModule::Precompiled(decoded) => {
            Ok(source_function_names(module, &decoded.program))
        }
        code_path::LoadedDiskModule::Source { source, .. } => {
            let validate = |s: &str| {
                if s.len() as u64 > limit { Err("module exceeds source size limit".to_owned()) } else { Ok(()) }
            };
            let mut loader = SnapshotLoader::new(directories, &validate, None);
            let (program, _) = loader.parse_module(module, &source, &path.with_extension("cer"))?;
            if program.module.as_deref() != Some(module) && !(compiled && program.module.is_none()) {
                return Ok(Vec::new());
            }
            Ok(source_function_names(module, &program))
        }
    }
}

impl Snapshot {
    /// Read an offline graph rooted in explicitly imported modules. The source
    /// validator runs before parsing every file and can apply the Shell's input
    /// depth, token and reserved-name limits.
    pub fn load(root: &Path, imports: &[String], validate_source: &dyn Fn(&str) -> std::result::Result<(), String>) -> Result<Self> {
        Self::load_on_path(root,&Default::default(),imports,validate_source,None)
    }
    pub fn load_on_path(root:&Path,path:&code_path::CodePath,imports:&[String],validate_source:&dyn Fn(&str)->std::result::Result<(),String>,previous:Option<&Self>)->Result<Self>{
        let root = root.canonicalize()
            .map_err(|error| Error(format!("cannot canonicalize project root: {error}")))?;
        if !root.is_dir() { return fail("project root must be a directory"); }
        let directories=path.directories(Some(&root))?;
        Self::load_from_directories(root, &directories, imports, validate_source, previous)
    }
    /// Resolve exclusively from embedded standard-library sources, including transitive imports.
    pub fn load_bundled(imports: &[String], previous: Option<&Self>) -> Result<Self> {
        Self::load_from_directories(PathBuf::new(), &[], imports, &|_| Ok(()),
            previous.filter(|snapshot| snapshot.root.as_os_str().is_empty()))
    }
    fn load_from_directories(root: PathBuf, directories: &[PathBuf], imports: &[String],
        validate_source: &dyn Fn(&str) -> std::result::Result<(), String>, previous: Option<&Self>) -> Result<Self> {
        let mut unique = HashSet::new();
        let mut resolved = Vec::new();
        for name in imports {
            if !valid_module(name) { return fail("unsafe or invalid module name"); }
            let key=code_path::resolve(name,directories,false)?;
            if unique.insert(key){resolved.push(key.to_owned());}
        }
        let imports = resolved;
        if let Some(prev) = previous {
            if imports.iter().all(|m| prev.loaded_set.contains(m)) {
                let mut reused = prev.clone();
                reused.root = root;
                reused.imports = imports;
                return Ok(reused);
            }
        }
        let mut loader = SnapshotLoader::new(directories, validate_source, previous);
        for module in &imports { loader.visit(module)?; }
        let new_modules = loader.modules;
        if let Some(prev) = previous {
            if new_modules.is_empty() {
                let mut reused = prev.clone();
                reused.root = root;
                reused.imports = imports;
                return Ok(reused);
            }
        }
        let mut module_names = previous.map(|p| p.module_names.clone()).unwrap_or_default();
        module_names.extend(new_modules.iter().map(|m| m.name.clone()));
        let mut functions = previous.map(|p| p.functions.clone()).unwrap_or_default();
        let mut types = previous.map(|p| p.types.clone()).unwrap_or_default();
        let mut symbols = previous.map(|p| p.symbols.clone()).unwrap_or_default();
        // No module is an executable entry: even a function called main keeps
        // its distinct module symbol and has no special return signature.
        exports_for_into(&new_modules, "", false, None, &mut functions, &mut types, &mut symbols)?;
        let (mut new_linked, impl_modules) = rewrite_modules(&new_modules, &functions, &types, true)?;
        let mut imported_aliases = previous.map(|p| p.imported_aliases.clone()).unwrap_or_default();
        imported_aliases.extend(new_linked.aliases.iter().cloned());
        if !imported_aliases.is_empty() {
            let mut external_nominal = HashMap::new();
            if let Some(prev) = previous {
                external_nominal.reserve(prev.linked_types.len());
                for decl in &prev.linked_types {
                    match decl.as_ref() {
                        TypeDecl::Struct(d) => { external_nominal.insert(d.name.clone(), d.type_params.len()); }
                        TypeDecl::Enum(d) => { external_nominal.insert(d.name.clone(), d.type_params.len()); }
                    }
                }
                for item in &prev.linked_items {
                    if let Item::Actor(actor) = item.as_ref() {
                        external_nominal.insert(actor.name.clone(), actor.type_params.len());
                    }
                }
            }
            new_linked.aliases = imported_aliases.clone();
            type_aliases::expand_with_nominal(&mut new_linked, &mut celc_parser::ReplySelectors::new(), &external_nominal).map_err(Error)?;
        }
        check_inherent_impls(new_linked.impls.iter().zip(impl_modules), &types)?;
        let prev_types_slice: &[Arc<TypeDecl>] = previous.map_or(&[], |p| p.linked_types.as_slice());
        check_public_interfaces_with_refs(
            prev_types_slice.iter().map(|t| t.as_ref()).chain(new_linked.types.iter()),
            &new_linked.types,
            &new_linked.items,
        )?;
        let mut linked_types = previous.map(|p| p.linked_types.clone()).unwrap_or_default();
        let old_types_len = linked_types.len();
        linked_types.extend(new_linked.types.into_iter().map(Arc::new));

        let mut linked_items = previous.map(|p| p.linked_items.clone()).unwrap_or_default();
        let old_items_len = linked_items.len();
        linked_items.extend(new_linked.items.into_iter().map(Arc::new));

        let mut linked_traits = previous.map(|p| p.linked_traits.clone()).unwrap_or_default();
        let old_traits_len = linked_traits.len();
        linked_traits.extend(new_linked.traits.into_iter().map(Arc::new));

        let mut linked_impls = previous.map(|p| p.linked_impls.clone()).unwrap_or_default();
        let old_impls_len = linked_impls.len();
        linked_impls.extend(new_linked.impls.into_iter().map(Arc::new));

        let mut linked_spans = previous.map(|p| p.linked_spans.clone()).unwrap_or_default();
        for (k, v) in new_linked.spans {
            linked_spans.insert(k, Arc::new(v));
        }

        let mut linked_type_index = previous.map(|p| p.linked_type_index.clone()).unwrap_or_default();
        for (offset, decl) in linked_types[old_types_len..].iter().enumerate() {
            linked_type_index.insert(declaration_name(decl).0.to_owned(), old_types_len + offset);
        }
        let mut linked_type_refs = previous.map(|p| p.linked_type_refs.clone()).unwrap_or_default();
        linked_type_refs.reserve(linked_types.len() - old_types_len);
        let mut trefs_buf = HashSet::new();
        for decl in &linked_types[old_types_len..] {
            trefs_buf.clear();
            match decl.as_ref() {
                TypeDecl::Struct(st) => { for f in &st.fields { collect_type_names(&f.ty, &mut trefs_buf); } }
                TypeDecl::Enum(en) => { for v in &en.variants { if let Some(p) = &v.payload { collect_type_names(p, &mut trefs_buf); } } }
            }
            let mut edges: Vec<usize> = trefs_buf.iter().filter_map(|r| linked_type_index.get(r).copied()).collect();
            edges.sort_unstable();
            edges.dedup();
            linked_type_refs.push(edges);
        }

        let mut linked_item_index = previous.map(|p| p.linked_item_index.clone()).unwrap_or_default();
        for (offset, item) in linked_items[old_items_len..].iter().enumerate() {
            let idx = old_items_len + offset;
            match item.as_ref() {
                Item::Function(f) => { linked_item_index.insert(f.name.clone(), idx); }
                Item::Actor(a) => { linked_item_index.insert(a.name.clone(), idx); }
            }
        }
        let mut linked_trait_index = previous.map(|p| p.linked_trait_index.clone()).unwrap_or_default();
        for (tr_idx, tr) in linked_traits.iter().enumerate().skip(old_traits_len) {
            linked_trait_index.insert(tr.name.clone(), tr_idx);
        }

        let mut external_nominal = previous.map(|p| p.external_nominal.clone()).unwrap_or_default();
        for decl in &linked_types[old_types_len..] {
            match decl.as_ref() {
                TypeDecl::Struct(d) => { external_nominal.insert(d.name.clone(), d.type_params.len()); }
                TypeDecl::Enum(d) => { external_nominal.insert(d.name.clone(), d.type_params.len()); }
            }
        }
        for item in &linked_items[old_items_len..] {
            if let Item::Actor(actor) = item.as_ref() {
                external_nominal.insert(actor.name.clone(), actor.type_params.len());
            }
        }

        let mut linked_item_refs = previous.map(|p| p.linked_item_refs.clone()).unwrap_or_default();
        let mut linked_item_type_refs = previous.map(|p| p.linked_item_type_refs.clone()).unwrap_or_default();
        let mut linked_item_trait_refs = previous.map(|p| p.linked_item_trait_refs.clone()).unwrap_or_default();
        linked_item_refs.reserve(linked_items.len() - old_items_len);
        linked_item_type_refs.reserve(linked_items.len() - old_items_len);
        linked_item_trait_refs.reserve(linked_items.len() - old_items_len);
        let mut refs_buf = HashSet::new();
        for item in &linked_items[old_items_len..] {
            refs_buf.clear();
            match item.as_ref() {
                Item::Function(f) => {
                    for b in f.type_bounds.iter().flatten() { collect_bound_names(b, &mut refs_buf); }
                    for w in &f.where_clause { collect_type_names(&w.ty, &mut refs_buf); collect_bound_names(&w.bound, &mut refs_buf); }
                    for p in &f.params { collect_type_names(&p.ty, &mut refs_buf); }
                    if let Some(o) = &f.output { collect_type_names(o, &mut refs_buf); }
                    collect_stmts_all_refs(&f.body, &mut refs_buf);
                }
                Item::Actor(actor) => {
                    for p in &actor.params { collect_type_names(&p.ty, &mut refs_buf); }
                    for field in &actor.state {
                        collect_type_names(&field.ty, &mut refs_buf);
                        collect_expr_all_refs(&field.initial, &mut refs_buf);
                    }
                    for h in &actor.handlers {
                        for p in &h.params { collect_type_names(&p.ty, &mut refs_buf); }
                        if let Some(o) = &h.output { collect_type_names(o, &mut refs_buf); }
                        collect_stmts_all_refs(&h.body, &mut refs_buf);
                    }
                    for u in &actor.upgrades { collect_stmts_all_refs(&u.body, &mut refs_buf); }
                }
            }
            let mut edges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_item_index.get(r).copied()).collect();
            edges.sort_unstable();
            edges.dedup();
            linked_item_refs.push(edges);
            let mut tedges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_type_index.get(r).copied()).collect();
            tedges.sort_unstable();
            tedges.dedup();
            linked_item_type_refs.push(tedges);
            let mut tredges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_trait_index.get(r).copied()).collect();
            tredges.sort_unstable();
            tredges.dedup();
            linked_item_trait_refs.push(tredges);
        }

        let mut linked_trait_item_refs = previous.map(|p| p.linked_trait_item_refs.clone()).unwrap_or_default();
        let mut linked_trait_type_refs = previous.map(|p| p.linked_trait_type_refs.clone()).unwrap_or_default();
        let mut linked_trait_trait_refs = previous.map(|p| p.linked_trait_trait_refs.clone()).unwrap_or_default();
        let mut linked_trait_impls = previous.map(|p| p.linked_trait_impls.clone()).unwrap_or_default();
        linked_trait_impls.resize(linked_traits.len(), Vec::new());
        for tr in &linked_traits[old_traits_len..] {
            refs_buf.clear();
            if let Some(sup) = &tr.supertraits { collect_bound_names(sup, &mut refs_buf); }
            for w in &tr.where_clause { collect_type_names(&w.ty, &mut refs_buf); collect_bound_names(&w.bound, &mut refs_buf); }
            for at in &tr.associated_types { if let Some(b) = &at.bound { collect_bound_names(b, &mut refs_buf); } }
            for m in &tr.methods {
                for p in &m.function.params { collect_type_names(&p.ty, &mut refs_buf); }
                if let Some(o) = &m.function.output { collect_type_names(o, &mut refs_buf); }
                collect_stmts_all_refs(&m.function.body, &mut refs_buf);
            }
            let mut iedges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_item_index.get(r).copied()).collect();
            iedges.sort_unstable(); iedges.dedup();
            linked_trait_item_refs.push(iedges);
            let mut tedges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_type_index.get(r).copied()).collect();
            tedges.sort_unstable(); tedges.dedup();
            linked_trait_type_refs.push(tedges);
            let mut tredges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_trait_index.get(r).copied()).collect();
            tredges.sort_unstable(); tredges.dedup();
            linked_trait_trait_refs.push(tredges);
        }

        let mut linked_impl_item_refs = previous.map(|p| p.linked_impl_item_refs.clone()).unwrap_or_default();
        let mut linked_impl_type_refs = previous.map(|p| p.linked_impl_type_refs.clone()).unwrap_or_default();
        let mut linked_impl_trait = previous.map(|p| p.linked_impl_trait.clone()).unwrap_or_default();
        let mut linked_type_impls = previous.map(|p| p.linked_type_impls.clone()).unwrap_or_default();
        linked_type_impls.resize(linked_types.len(), Vec::new());
        let mut linked_method_impls = previous.map(|p| p.linked_method_impls.clone()).unwrap_or_default();
        for (imp_idx, imp) in linked_impls.iter().enumerate().skip(old_impls_len) {
            refs_buf.clear();
            collect_type_names(&imp.for_type, &mut refs_buf);
            for b in imp.type_bounds.iter().flatten() { collect_bound_names(b, &mut refs_buf); }
            for w in &imp.where_clause { collect_type_names(&w.ty, &mut refs_buf); collect_bound_names(&w.bound, &mut refs_buf); }
            for at in &imp.associated_types { collect_type_names(&at.ty, &mut refs_buf); }
            for m in &imp.methods {
                for p in &m.params { collect_type_names(&p.ty, &mut refs_buf); }
                if let Some(o) = &m.output { collect_type_names(o, &mut refs_buf); }
                collect_stmts_all_refs(&m.body, &mut refs_buf);
                linked_method_impls.entry(m.name.clone()).or_default().push(imp_idx);
            }
            let mut iedges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_item_index.get(r).copied()).collect();
            iedges.sort_unstable(); iedges.dedup();
            linked_impl_item_refs.push(iedges);
            let mut tedges: Vec<usize> = refs_buf.iter().filter_map(|r| linked_type_index.get(r).copied()).collect();
            tedges.sort_unstable(); tedges.dedup();
            linked_impl_type_refs.push(tedges);
            let tr_opt = if imp.trait_name.is_empty() { None } else { linked_trait_index.get(&imp.trait_name).copied() };
            linked_impl_trait.push(tr_opt);
            if let Some(tr_idx) = tr_opt {
                linked_trait_impls[tr_idx].push(imp_idx);
            }
            if let Some(&tidx) = linked_type_index.get(&imp.for_type.name) {
                linked_type_impls[tidx].push(imp_idx);
            }
        }

        let mut linked_list_helpers = previous.map(|p| p.linked_list_helpers.clone()).unwrap_or_default();
        if linked_list_helpers.is_empty() {
            if let Some(list_fns) = functions.get(LIST_MODULE) {
                for helper in [LIST_TAIL_HELPER, "scan_pattern_prefix", "skip_pattern_prefix", "build_literal_link", "pattern_is_cons", "pattern_head", "pattern_tail"] {
                    if let Some(exp) = list_fns.get(helper) {
                        if let Some(&idx) = linked_item_index.get(&exp.symbol) {
                            linked_list_helpers.push(idx);
                        }
                    }
                }
            }
        }

        let has_new_non_bundled = new_modules.iter().any(|m| !code_path::is_bundled_key(&m.name));
        let (linked_base_roots, linked_base_type_roots) = if !has_new_non_bundled {
            (
                previous.map(|p| p.linked_base_roots.clone()).unwrap_or_default(),
                previous.map(|p| p.linked_base_type_roots.clone()).unwrap_or_default(),
            )
        } else {
            let mut base_visited = vec![false; linked_items.len()];
            let mut base_queue = Vec::new();
            let mut base_type_visited = vec![false; linked_types.len()];
            let mut base_type_queue = Vec::new();
            if let Some(prev) = previous {
                for &idx in &prev.linked_base_roots { base_visited[idx] = true; }
                for &tidx in &prev.linked_base_type_roots { base_type_visited[tidx] = true; }
            }
            let seed_idx = |idx: usize, vis: &mut [bool], q: &mut Vec<usize>| {
                if !vis[idx] { vis[idx] = true; q.push(idx); }
            };
            for m in &new_modules {
                if !code_path::is_bundled_key(&m.name) {
                    if let Some(exports) = functions.get(&m.name) {
                        for exp in exports.values() {
                            if let Some(&idx) = linked_item_index.get(&exp.symbol) {
                                seed_idx(idx, &mut base_visited, &mut base_queue);
                            }
                        }
                    }
                    if let Some(table) = types.get(&m.name) {
                        for exp in table.values() {
                            if exp.actor {
                                if let Some(&idx) = linked_item_index.get(&exp.symbol) {
                                    seed_idx(idx, &mut base_visited, &mut base_queue);
                                }
                            } else if let Some(&tidx) = linked_type_index.get(&exp.symbol) {
                                seed_idx(tidx, &mut base_type_visited, &mut base_type_queue);
                            }
                        }
                    }
                }
            }

            while let Some(idx) = base_queue.pop() {
                for &tidx in &linked_item_type_refs[idx] {
                    seed_idx(tidx, &mut base_type_visited, &mut base_type_queue);
                }
                for &next in &linked_item_refs[idx] {
                    seed_idx(next, &mut base_visited, &mut base_queue);
                }
            }
            while let Some(tidx) = base_type_queue.pop() {
                for &next in &linked_type_refs[tidx] {
                    seed_idx(next, &mut base_type_visited, &mut base_type_queue);
                }
            }
            (
                base_visited.iter().enumerate().filter_map(|(idx, &v)| v.then_some(idx)).collect(),
                base_type_visited.iter().enumerate().filter_map(|(idx, &v)| v.then_some(idx)).collect(),
            )
        };

        let mut trusted_types = previous.map(|p| p.trusted_types.clone()).unwrap_or_default();
        let mut display_types = if has_new_non_bundled {
            HashMap::new()
        } else {
            previous.map(|p| p.display_types.clone()).unwrap_or_default()
        };
        if has_new_non_bundled {
            for (module, table) in &types {
                for (name, export) in table {
                    let owner = code_path::display_name(module, |short| types.contains_key(short));
                    display_types.insert(export.symbol.clone(), format!("{}::{name}", owner.replace('.', "::")));
                }
            }
        }
        for m in &new_modules {
            if let Some(table) = types.get(&m.name) {
                for (name, export) in table {
                    trusted_types.insert(export.symbol.clone(), export.clone());
                    if !has_new_non_bundled {
                        let owner = code_path::display_name(&m.name, |short| types.contains_key(short));
                        display_types.insert(export.symbol.clone(), format!("{}::{name}", owner.replace('.', "::")));
                    }
                }
            }
        }
        Ok(Self {
            root,
            imports,
            source_bytes: loader.source_bytes,
            exported_macros: loader.exported_macros,
            module_names,
            loaded_set: loader.loaded,
            symbols,
            functions,
            types,
            linked_types,
            linked_items,
            linked_traits,
            linked_impls,
            linked_spans,
            imported_aliases,
            linked_item_index,
            linked_item_refs,
            linked_item_type_refs,
            linked_base_roots,
            linked_list_helpers,
            linked_type_index,
            linked_type_refs,
            linked_base_type_roots,
            linked_trait_index,
            linked_trait_item_refs,
            linked_trait_type_refs,
            linked_trait_trait_refs,
            linked_item_trait_refs,
            linked_impl_item_refs,
            linked_impl_type_refs,
            linked_impl_trait,
            linked_type_impls,
            linked_trait_impls,
            linked_method_impls,
            external_nominal,
            trusted_types,
            display_types,
        })
    }

    /// Resolve compiler-owned Shell AST against this immutable graph. User
    /// input must already have rejected `__cel_` identifiers. The one generated
    /// entry definition and exact retained nominal type symbols are supported;
    /// arbitrary compiler-prefixed definitions and function references are not.
    pub fn link_shell(&self, program: &Program) -> Result<Program> {
        self.link_shell_with_selectors(program, &mut celc_parser::ReplySelectors::new())
    }

    pub fn link_shell_with_selectors(&self, program: &Program, selectors: &mut celc_parser::ReplySelectors) -> Result<Program> {
        self.link_shell_with_roots(program, selectors, Vec::new())
    }

    /// Retained function values may reference a module without appearing in the current AST.
    pub fn link_shell_with_roots(&self, program: &Program, selectors: &mut celc_parser::ReplySelectors, retained: Vec<String>) -> Result<Program> {
        if program.module.is_some() || !program.imports.is_empty() {
            return fail("Shell AST cannot declare a module or imports");
        }
        let mut local_names = HashSet::new();
        let mut function_table = HashMap::new();
        let mut type_table = HashMap::new();
        for declaration in &program.types {
            let (name, public) = declaration_name(declaration);
            if !shell_identifier(name) || reserved_linker(name) || builtin(name) || builtin_type(name) {
                return fail("Shell type uses an invalid or reserved compiler name");
            }
            if !local_names.insert(name.to_owned()) { return fail(format!("duplicate Shell declaration {name}")); }
            let variants = match declaration {
                TypeDecl::Struct(_) => None,
                TypeDecl::Enum(declaration) => Some(declaration.variants.iter().map(|variant| variant.name.clone()).collect()),
            };
            let arity=match declaration{TypeDecl::Struct(s)=>s.type_params.len(),TypeDecl::Enum(e)=>e.type_params.len()};
            type_table.insert(name.to_owned(), TypeExport { symbol: name.to_owned(), public, variants, actor: false, arity,is_trait:false });
        }
        for alias in &program.aliases {
            let name = &alias.name;
            if !shell_identifier(name) || reserved_linker(name) || builtin(name) || builtin_type(name) || !local_names.insert(name.clone()) {
                return fail(format!("duplicate or reserved Shell type alias {name}"));
            }
            type_table.insert(name.clone(), TypeExport { symbol: name.clone(), public: alias.public,
                variants: None, actor: false, arity: alias.type_params.len(), is_trait: false });
        }
        for t in &program.traits{if reserved_linker(&t.name)||builtin_type(&t.name)||!local_names.insert(t.name.clone()){return fail("invalid Shell trait declaration");}type_table.insert(t.name.clone(),TypeExport{symbol:t.name.clone(),public:true,variants:Some(t.methods.iter().map(|m|m.function.name.clone()).collect()),actor:false,arity:0,is_trait:true});}
        for item in &program.items {
            if let Item::Actor(actor) = item {
                if !shell_identifier(&actor.name) || reserved_linker(&actor.name) || builtin(&actor.name) || builtin_type(&actor.name) || actor_operation(&actor.name) {
                    return fail("Shell Actor uses an invalid or reserved name");
                }
                if !local_names.insert(actor.name.clone()) { return fail(format!("duplicate Shell declaration {}", actor.name)); }
                type_table.insert(actor.name.clone(), TypeExport {
                    symbol: actor.name.clone(), public: true, actor: true, is_trait: false, arity: actor.type_params.len(),
                    variants: Some(actor.handlers.iter().map(|handler| handler.name.clone()).collect()),
                });
                continue;
            }
            let Item::Function(function) = item else { unreachable!() };
            if !shell_identifier(&function.name) ||
                (reserved_linker(&function.name) && function.name != SHELL_ENTRY && !celc_parser::is_anonymous_name(&function.name)
                    && celc_parser::constant_name(&function.name).is_none()) ||
                function.type_params.iter().any(|name| reserved_linker(name)) || builtin(&function.name) {
                return fail("Shell function or generic parameter uses an invalid or reserved compiler name");
            }
            if !local_names.insert(function.name.clone()) { return fail(format!("duplicate Shell declaration {}", function.name)); }
            let defaults=(0..function.params.len()).map(|i|program.items.iter().any(|item|matches!(item,Item::Function(f)if f.name==celc_parser::call_lowering::default_helper_name(&function.name,i)))).collect();
            function_table.insert(function.name.clone(), Export { symbol: function.name.clone(), public: function.public, arity: function.params.len(), parameters: function.params.iter().map(|p|p.name.clone()).collect(),defaults });
        }
        let mut shell_program = program.clone();
        shell_program.imports = self.imports.clone();
        let module = Module { name: SHELL_MODULE.into(), program: shell_program, artifact_info: None, module_info_attached: false };
        let resolver = Resolver { module: &module, functions: &self.functions, types: &self.types,
            allow_async: true, trusted_types: Some(&self.trusted_types),
            local_functions: Some(&function_table), local_types: Some(&type_table),
            locals: HashSet::new(), parameters: Vec::new() };
        let mut shell_linked = Program {
            module: None, imports: Vec::new(),
            types: Vec::with_capacity(program.types.len()),
            aliases: Vec::with_capacity(self.imported_aliases.len() + program.aliases.len()),
            traits: Vec::new(), impls: Vec::new(),
            items: Vec::with_capacity(program.items.len()),
            spans: Default::default(),
        };
        let (traits, impls) = rewrite_traits(&module, &resolver)?;
        shell_linked.traits.extend(traits);
        shell_linked.impls.extend(impls);
        for declaration in &program.types { shell_linked.types.push(rewrite_declaration(declaration, &resolver)?); }
        if !self.imported_aliases.is_empty() || !program.aliases.is_empty() {
            shell_linked.aliases.extend(self.imported_aliases.iter().cloned());
            for alias in &program.aliases { shell_linked.aliases.push(rewrite_alias(alias, &resolver)?); }
        }
        for item in &program.items {
            if let Item::Actor(actor) = item {
                shell_linked.items.push(Item::Actor(rewrite_actor(actor, &resolver)?));
                continue;
            }
            let Item::Function(function) = item else { unreachable!() };
            let mut emitted = function.clone();
            emitted.type_bounds = resolver.bounds(&function.type_bounds, &function.type_params)?;
            emitted.where_clause = resolver.predicates(&function.where_clause, &function.type_params)?;
            for parameter in &mut emitted.params { parameter.ty = resolver.ty(&parameter.ty, &function.type_params)?; }
            emitted.output = function.output.as_ref().map(|ty| resolver.ty(ty, &function.type_params)).transpose()?;
            emitted.body = rewrite_function_body(function, &resolver)?;
            shell_linked.items.push(Item::Function(emitted));
        }
        for selector in selectors.values_mut() { *selector = rewrite_expr(selector, &resolver)?; }
        if !shell_linked.aliases.is_empty() {
            type_aliases::expand_with_nominal(&mut shell_linked, selectors, &self.external_nominal).map_err(Error)?;
        }
        if !shell_linked.impls.is_empty() {
            for implementation in shell_linked.impls.iter().filter(|imp| imp.is_inherent()) {
                let local = module.program.types.iter().any(|ty| {
                    let (name, _) = declaration_name(ty);
                    type_table.get(name).is_some_and(|e| e.symbol == implementation.for_type.name)
                });
                if !local { return fail("inherent impl must target a struct or enum declared in its module"); }
            }
        }
        // Reachability BFS over pre-indexed Snapshot items & types without cloning unreachable stdlib ASTs.
        let mut visited = vec![false; self.linked_items.len()];
        let mut queue = Vec::new();
        for &idx in &self.linked_base_roots {
            visited[idx] = true;
            queue.push(idx);
        }
        let mut type_visited = vec![false; self.linked_types.len()];
        let mut type_queue = Vec::new();
        for &tidx in &self.linked_base_type_roots {
            type_visited[tidx] = true;
            type_queue.push(tidx);
        }
        let mut trait_visited = vec![false; self.linked_traits.len()];
        let mut trait_queue = Vec::new();
        let mut impl_visited = vec![false; self.linked_impls.len()];
        let mut impl_queue = Vec::new();
        let mut shell_refs = HashSet::new();
        for name in retained {
            if let Some(&idx) = self.linked_item_index.get(&name) {
                if !visited[idx] { visited[idx] = true; queue.push(idx); }
            }
            if let Some(&tidx) = self.linked_type_index.get(&name) {
                if !type_visited[tidx] { type_visited[tidx] = true; type_queue.push(tidx); }
            }
        }
        for decl in &shell_linked.types {
            match decl {
                TypeDecl::Struct(st) => { for f in &st.fields { collect_type_names(&f.ty, &mut shell_refs); } }
                TypeDecl::Enum(en) => { for v in &en.variants { if let Some(p) = &v.payload { collect_type_names(p, &mut shell_refs); } } }
            }
        }
        for item in &shell_linked.items {
            match item {
                Item::Function(f) => {
                    for b in f.type_bounds.iter().flatten() { collect_bound_names(b, &mut shell_refs); }
                    for w in &f.where_clause { collect_type_names(&w.ty, &mut shell_refs); collect_bound_names(&w.bound, &mut shell_refs); }
                    for p in &f.params { collect_type_names(&p.ty, &mut shell_refs); }
                    if let Some(o) = &f.output { collect_type_names(o, &mut shell_refs); }
                    collect_stmts_all_refs(&f.body, &mut shell_refs);
                }
                Item::Actor(actor) => {
                    for p in &actor.params { collect_type_names(&p.ty, &mut shell_refs); }
                    for field in &actor.state {
                        collect_type_names(&field.ty, &mut shell_refs);
                        collect_expr_all_refs(&field.initial, &mut shell_refs);
                    }
                    for h in &actor.handlers {
                        for p in &h.params { collect_type_names(&p.ty, &mut shell_refs); }
                        if let Some(o) = &h.output { collect_type_names(o, &mut shell_refs); }
                        collect_stmts_all_refs(&h.body, &mut shell_refs);
                    }
                    for u in &actor.upgrades { collect_stmts_all_refs(&u.body, &mut shell_refs); }
                }
            }
        }
        for imp in &shell_linked.impls {
            if !imp.trait_name.is_empty() { shell_refs.insert(imp.trait_name.clone()); }
            collect_type_names(&imp.for_type, &mut shell_refs);
            for m in &imp.methods {
                for p in &m.params { collect_type_names(&p.ty, &mut shell_refs); }
                if let Some(o) = &m.output { collect_type_names(o, &mut shell_refs); }
                collect_stmts_all_refs(&m.body, &mut shell_refs);
            }
        }
        for tr in &shell_linked.traits {
            for m in &tr.methods {
                for p in &m.function.params { collect_type_names(&p.ty, &mut shell_refs); }
                if let Some(o) = &m.function.output { collect_type_names(o, &mut shell_refs); }
                collect_stmts_all_refs(&m.function.body, &mut shell_refs);
            }
        }
        for selector in selectors.values() { collect_expr_all_refs(selector, &mut shell_refs); }
        let mut uses_list = false;
        for name in shell_refs {
            if name.contains("_4_list") || name == "List" { uses_list = true; }
            if let Some(&idx) = self.linked_item_index.get(&name) {
                if !visited[idx] { visited[idx] = true; queue.push(idx); }
            }
            if let Some(&tidx) = self.linked_type_index.get(&name) {
                if !type_visited[tidx] { type_visited[tidx] = true; type_queue.push(tidx); }
            }
            if let Some(&tr_idx) = self.linked_trait_index.get(&name) {
                if !trait_visited[tr_idx] { trait_visited[tr_idx] = true; trait_queue.push(tr_idx); }
            }
            if let Some(imps) = self.linked_method_impls.get(&name) {
                for &imp_idx in imps {
                    if !impl_visited[imp_idx] { impl_visited[imp_idx] = true; impl_queue.push(imp_idx); }
                }
            }
        }
        if uses_list {
            for &idx in &self.linked_list_helpers {
                if !visited[idx] { visited[idx] = true; queue.push(idx); }
            }
        }
        while !queue.is_empty() || !type_queue.is_empty() || !trait_queue.is_empty() || !impl_queue.is_empty() {
            while let Some(idx) = queue.pop() {
                for &tidx in &self.linked_item_type_refs[idx] {
                    if !type_visited[tidx] { type_visited[tidx] = true; type_queue.push(tidx); }
                }
                for &tr_idx in &self.linked_item_trait_refs[idx] {
                    if !trait_visited[tr_idx] { trait_visited[tr_idx] = true; trait_queue.push(tr_idx); }
                }
                for &next in &self.linked_item_refs[idx] {
                    if !visited[next] { visited[next] = true; queue.push(next); }
                }
            }
            while let Some(tidx) = type_queue.pop() {
                for &next in &self.linked_type_refs[tidx] {
                    if !type_visited[next] { type_visited[next] = true; type_queue.push(next); }
                }
                for &imp_idx in &self.linked_type_impls[tidx] {
                    if !impl_visited[imp_idx] { impl_visited[imp_idx] = true; impl_queue.push(imp_idx); }
                }
            }
            while let Some(tr_idx) = trait_queue.pop() {
                for &idx in &self.linked_trait_item_refs[tr_idx] {
                    if !visited[idx] { visited[idx] = true; queue.push(idx); }
                }
                for &tidx in &self.linked_trait_type_refs[tr_idx] {
                    if !type_visited[tidx] { type_visited[tidx] = true; type_queue.push(tidx); }
                }
                for &next_tr in &self.linked_trait_trait_refs[tr_idx] {
                    if !trait_visited[next_tr] { trait_visited[next_tr] = true; trait_queue.push(next_tr); }
                }
                for &imp_idx in &self.linked_trait_impls[tr_idx] {
                    if !impl_visited[imp_idx] { impl_visited[imp_idx] = true; impl_queue.push(imp_idx); }
                }
            }
            while let Some(imp_idx) = impl_queue.pop() {
                for &idx in &self.linked_impl_item_refs[imp_idx] {
                    if !visited[idx] { visited[idx] = true; queue.push(idx); }
                }
                for &tidx in &self.linked_impl_type_refs[imp_idx] {
                    if !type_visited[tidx] { type_visited[tidx] = true; type_queue.push(tidx); }
                }
                if let Some(tr_idx) = self.linked_impl_trait[imp_idx] {
                    if !trait_visited[tr_idx] { trait_visited[tr_idx] = true; trait_queue.push(tr_idx); }
                }
            }
        }
        let mut kept_types = Vec::with_capacity(shell_linked.types.len() + 8);
        for (tidx, decl) in self.linked_types.iter().enumerate() {
            if type_visited[tidx] {
                kept_types.push((**decl).clone());
            }
        }
        kept_types.extend(shell_linked.types.iter().cloned());
        check_public_interfaces_with_context(&kept_types, &shell_linked.types, &shell_linked.items)?;
        let mut items = Vec::with_capacity(shell_linked.items.len() + 16);
        let mut spans = HashMap::new();
        for (idx, item) in self.linked_items.iter().enumerate() {
            if visited[idx] {
                if !self.linked_spans.is_empty() {
                    let name = match item.as_ref() { Item::Function(f) => &f.name, Item::Actor(a) => &a.name };
                    if let Some(sp) = self.linked_spans.get(name) {
                        spans.insert(name.clone(), (**sp).clone());
                    }
                }
                items.push((**item).clone());
            }
        }
        items.extend(shell_linked.items);
        let mut traits: Vec<_> = self.linked_traits.iter().enumerate()
            .filter(|&(i, _)| trait_visited[i]).map(|(_, t)| (**t).clone()).collect();
        traits.extend(shell_linked.traits);
        let mut impls: Vec<_> = self.linked_impls.iter().enumerate()
            .filter(|&(i, _)| impl_visited[i]).map(|(_, imp)| (**imp).clone()).collect();
        impls.extend(shell_linked.impls);
        Ok(Program {
            module: None,
            imports: Vec::new(),
            types: kept_types,
            aliases: shell_linked.aliases,
            traits,
            impls,
            items,
            spans,
        })
    }

    pub fn imports(&self) -> &[String] { &self.imports }

    pub fn has_imported_function(&self, name: &str) -> bool {
        self.imports.iter().any(|module| self.functions.get(module).is_some_and(|exports| exports.contains_key(name)))
    }

    pub fn modules(&self) -> Vec<&str> {
        let mut modules = self.module_names.iter().map(|name| name.as_str()).collect::<Vec<_>>();
        modules.sort_unstable();
        modules
    }

    pub fn exported_functions(&self, module: &str) -> Vec<&str> {
        let canonical = crate::canonical_standard_name(module).unwrap_or(module);
        self.functions
            .get(module)
            .or_else(|| self.functions.get(canonical))
            .map(|exports| {
                let mut names: Vec<&str> = exports
                    .iter()
                    .filter(|(name, export)| export.public && !reserved_linker(name))
                    .map(|(name, _)| celc_parser::call_lowering::base_name(name))
                    .collect();
                names.sort_unstable();
                names.dedup();
                names
            })
            .unwrap_or_default()
    }

    pub fn unqualified_functions(&self) -> Vec<&str> {
        let mut owners = std::collections::BTreeMap::new();
        for module in &self.imports {
            if let Some(exports) = self.functions.get(module) {
                for (name, export) in exports {
                    if export.public && !reserved_linker(name) {
                        let name = celc_parser::call_lowering::base_name(name);
                        *owners.entry((name, export.arity)).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut names = owners.into_iter().filter_map(|((name, _), count)| (count == 1).then_some(name))
            .collect::<Vec<_>>();
        names.dedup();
        names
    }

    pub fn root(&self) -> &Path { &self.root }

    pub fn display_type(&self, linked: &str) -> Option<String> { self.display_types.get(linked).cloned() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Sources(PathBuf);
    impl Sources {
        fn new() -> Self {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let root = std::env::temp_dir().join(format!("cel-shell-modules-{}-{stamp}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn write(&self, module: &str, source: &str) {
            let path = filename(&self.0, module).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
        fn load(&self, imports: &[&str]) -> Result<Snapshot> {
            Snapshot::load(&self.0, &imports.iter().map(|name| (*name).into()).collect::<Vec<_>>(), &|_| Ok(()))
        }
    }
    impl Drop for Sources {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }
    fn parse(source: &str) -> Program { celc_parser::parse(source).unwrap() }
    fn function<'a>(program: &'a Program, name: &str) -> &'a Function {
        program.items.iter().find_map(|item| match item {
            Item::Function(function) if function.name == name => Some(function), _ => None,
        }).unwrap()
    }
    fn failure<T>(result: Result<T>) -> String {
        match result { Err(error) => error.0, Ok(_) => panic!("expected an error") }
    }

    #[test]
    fn no_main_required_and_linking_does_not_read_changed_sources() {
        let source = Sources::new();
        source.write("app.math", "module app.math; fn twice(value:i64)->i64{return value*2;}");
        let snapshot = source.load(&["app.math"]).unwrap();
        source.write("app.math", "invalid replacement source");
        let linked = snapshot.link_shell(&parse("fn call()->i64{return twice(21);}")).unwrap();
        assert!(function(&linked, "call").body.iter().any(|statement| matches!(statement,
            Statement::Return(Some(Expr::Call { callee, .. })) if
                **callee == Expr::Variable("__cel_mod_3_app_4_math__twice".into()))));
        assert!(source.load(&["app.math"]).is_err());
        assert_eq!(snapshot.imports(), &["app.math"]);
        assert_eq!(snapshot.modules(), vec!["app.math"]);
        assert_eq!(snapshot.root(), source.0.canonicalize().unwrap());
    }

    #[test]
    fn transitive_modules_are_linked_but_are_not_shell_imports() {
        let source = Sources::new();
        source.write("app.hidden", "module app.hidden; fn secret()->i64{return 3;}");
        source.write("app.api", "module app.api; import app.hidden; fn value()->i64{return secret();}");
        let snapshot = source.load(&["app.api"]).unwrap();
        assert_eq!(snapshot.modules(), vec!["app.api", "app.hidden"]);
        assert!(snapshot.link_shell(&parse("fn call()->i64{return value();}")).is_ok());
        assert!(snapshot.link_shell(&parse("fn call()->i64{return secret();}")).is_err());
        // D8: qualified calls do not require explicit import.
        assert!(snapshot.link_shell(&parse("fn call()->i64{return app::hidden::secret();}")).is_ok());
        assert!(source.load(&["app.api", "app.hidden"]).unwrap()
            .link_shell(&parse("fn call()->i64{return app::hidden::secret();}")).is_ok());
    }

    #[test]
    fn shell_names_shadow_imports_and_generic_parameters_remain_local() {
        let source = Sources::new();
        source.write("app.api", "module app.api; struct Point{x:i64} fn value()->i64{return 3;}");
        let snapshot = source.load(&["app.api"]).unwrap();
        let linked = snapshot.link_shell(&parse("struct Point{y:bool} fn value()->i64{return 7;} fn own(p:Point)->i64{return value();} fn id<T>(value:T)->T{return value;}" )).unwrap();
        assert_eq!(function(&linked, "own").params[0].ty.name, "Point");
        assert!(matches!(&function(&linked, "own").body[0],
            Statement::Return(Some(Expr::Call { callee, .. })) if **callee == Expr::Variable("value".into())));
        assert_eq!(function(&linked, "id").params[0].ty.name, "T");
        assert_eq!(function(&linked, "id").output.as_ref().unwrap().name, "T");
        assert_eq!(linked.types.len(), 2);
        assert!(linked.types.iter().any(|declaration| declaration_name(declaration).0 == "Point"));
    }

    #[test]
    fn loading_modules_preserves_unicode_shell_identifiers() {
        let source = Sources::new();
        source.write("app.api", "module app.api; fn value()->i64{return 3;}");
        let snapshot = source.load(&["app.api"]).unwrap();
        let linked = snapshot.link_shell(&parse("struct 点{x:i64} fn 值()->i64{return value();} fn read(p:点)->i64{return 值();}")).unwrap();
        assert_eq!(function(&linked, "read").params[0].ty.name, "点");
        assert!(matches!(&function(&linked, "read").body[0],
            Statement::Return(Some(Expr::Call { callee, .. })) if **callee == Expr::Variable("值".into())));
    }

    #[test]
    fn retained_nominal_types_require_an_exact_snapshot_symbol() {
        let source = Sources::new();
        source.write("app.model", "module app.model; struct Thing{value:i64}");
        let snapshot = source.load(&["app.model"]).unwrap();
        let symbol = mangle_type("app.model", "Thing").unwrap();
        assert_eq!(snapshot.display_type(&symbol).as_deref(), Some("app::model::Thing"));
        let mut program = parse("fn input(value:Thing){}");
        let Item::Function(entry) = &mut program.items[0] else { unreachable!() };
        entry.name = SHELL_ENTRY.into();
        entry.public = false;
        entry.params[0].ty.name = symbol.clone();
        let linked = snapshot.link_shell(&program).unwrap();
        assert_eq!(function(&linked, SHELL_ENTRY).params[0].ty.name, symbol);
        let Item::Function(entry) = &mut program.items[0] else { unreachable!() };
        entry.params[0].ty.name = "__cel_type_forged".into();
        assert!(failure(snapshot.link_shell(&program)).contains("reserved type reference"));
        assert!(failure(snapshot.link_shell(&parse("fn __cel_shell_other(){}"))).contains("reserved compiler name"));
        assert!(snapshot.link_shell(&parse("fn call(){__cel_mod_3_app_5_model__forged();}")).is_err());
    }

    #[test]
    fn imported_nominal_types_and_variants_resolve_qualified_and_unqualified() {
        let source = Sources::new();
        source.write("app.model", "module app.model; struct Point{x:i64} enum Choice{Empty,Value(i64)}");
        let snapshot = source.load(&["app.model"]).unwrap();
        let linked = snapshot.link_shell(&parse("fn point()->Point{return app::model::Point{x:1};} fn choice()->app::model::Choice{return Choice::Value(3);}")).unwrap();
        assert_eq!(function(&linked, "point").output.as_ref().unwrap().name, mangle_type("app.model", "Point").unwrap());
        assert_eq!(function(&linked, "choice").output.as_ref().unwrap().name, mangle_type("app.model", "Choice").unwrap());
    }

    #[test]
    fn validation_precedes_parsing_and_cycles_are_rejected() {
        let source = Sources::new();
        source.write("app.bad", "not valid syntax");
        let calls = Cell::new(0);
        let error = failure(Snapshot::load(&source.0, &["app.bad".into()], &|_| {
            calls.set(calls.get() + 1);
            Err("source validator rejected input".into())
        }));
        assert_eq!(calls.get(), 1);
        assert!(error.contains("source validator rejected input"));
        source.write("app.bad", "module app.bad; import app.other;");
        source.write("app.other", "module app.other; import app.bad;");
        assert!(failure(source.load(&["app.bad"])).contains("cyclic"));
    }

    #[test]
    fn async_module_and_shell_functions_preserve_builtin_awaits() {
        let source = Sources::new();
        source.write("app.waiter", "module app.waiter; async fn delayed(value:i64)->i64 { await std::time::sleep_ms(1); return value; }");
        let snapshot = source.load(&["app.waiter"]).unwrap();
        let linked = snapshot.link_shell(&parse("async fn relay(value:i64)->i64 { return await app.waiter.delayed(value); }")).unwrap();
        let delayed_name = mangle("app.waiter", "delayed", "").unwrap();
        let delayed = function(&linked, &delayed_name);
        assert!(delayed.is_async);
        assert!(matches!(&delayed.body[0], Statement::Expr(Expr::Unary { operator, operand })
            if operator == "await" && matches!(operand.as_ref(), Expr::Call { callee, .. }
                if **callee == Expr::Variable("std::time::sleep_ms".into()))));
        let relay = function(&linked, "relay");
        assert!(relay.is_async);
        assert!(matches!(&relay.body[0], Statement::Return(Some(Expr::Unary { operator, operand }))
            if operator == "await" && matches!(operand.as_ref(), Expr::Call { callee, .. }
                if **callee == Expr::Variable(delayed_name))));
    }

    #[test]
    fn large_shell_modules_and_graphs_load_without_artificial_caps() {
        let source = Sources::new();
        let mut large = String::from("module app.large;\n");
        large.push_str(&" ".repeat(70 * 1024));
        source.write("app.large", &large);
        assert!(source.load(&["app.large"]).is_ok());
        for index in 0..70 {
            source.write(&format!("app.m{index}"), &format!("module app.m{index}; {}",
                if index < 69 { format!("import app.m{};", index + 1) } else { String::new() }));
        }
        assert!(source.load(&["app.m0"]).is_ok());
    }
}
