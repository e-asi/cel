use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use celc_parser::{Expr, Function, Item, MatchArm, Pattern, Program, Statement, Type, TypeDecl};

/// Pre-scan raw source for `?mod:MACRO` references so peer modules exporting
/// macros are loaded before parsing this module.
pub(super) fn scan_macro_module_refs(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip line comments (`// ...`; `%` is the remainder operator in Cel, not a comment)
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip block comments (`/* ... */`, supporting nesting)
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Skip string and char/atom literals (`"..."` and `'...'`)
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'?' {
            let start = i + 1;
            let mut j = start;
            if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b':') && bytes.get(j + 1) == Some(&b':') {
                    let mod_name = &source[start..j];
                    if seen.insert(mod_name.to_owned()) {
                        out.push(mod_name.to_owned());
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Scan `root` recursively (bounded) for a flat module `<name>.cer`.
/// Rejects duplicate module files with the same flat name in different directories.
pub(super) fn find_flat_module_file(root: &Path, module: &str) -> Result<Option<PathBuf>, String> {
    if module.contains('.') {
        return Ok(None);
    }
    let target_name = format!("{module}.cer");
    let mut stack = vec![root.to_path_buf()];
    let mut found: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue; };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue; };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(target_name.as_str()) {
                if let Ok(text) = fs::read_to_string(&path) {
                    if let Some(declared) = declared_module_header(&text) {
                        if declared != module {
                            continue;
                        }
                    }
                }
                found.push(path);
            }
        }
    }
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.into_iter().next()),
        _ => Err(format!(
            "duplicate module {module} found in multiple paths: {}",
            found.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Collect candidate flat module prefixes referenced via `mod:func(...)`,
/// `mod:CONST`, or `mod::Type` so callers do not need explicit `import` lines.
pub(super) fn referenced_modules(program: &Program) -> Vec<String> {
    discover(program, false)
}

struct References<'a> {
    locals: HashSet<&'a str>,
    seen: HashSet<String>,
    modules: Vec<String>,
    shell: bool,
    auto_cel: bool,
}

impl References<'_> {
    fn add(&mut self, candidate: &str) {
        if !candidate.is_empty()
            && !self.locals.contains(candidate.split('.').next().unwrap_or(candidate))
            && !matches!(candidate, "std" | "Self" | "Option" | "Result" | "Vec" | "Map" | "Binary")
            && self.seen.insert(candidate.to_owned())
        {
            self.modules.push(candidate.to_owned());
        }
    }
}

pub(super) fn discover(program: &Program, shell: bool) -> Vec<String> {
    let mut locals: HashSet<&str> = HashSet::new();
    for item in &program.items {
        match item {
            Item::Function(f) => { locals.insert(f.name.as_str()); }
            Item::Actor(a) => { locals.insert(a.name.as_str()); }
        }
    }
    for decl in &program.types {
        match decl {
            TypeDecl::Struct(s) => { locals.insert(s.name.as_str()); }
            TypeDecl::Enum(e) => { locals.insert(e.name.as_str()); }
        }
    }
    for alias in &program.aliases {
        locals.insert(alias.name.as_str());
    }
    for t in &program.traits {
        locals.insert(t.name.as_str());
    }
    let mut record = References { locals, modules: Vec::new(), seen: HashSet::new(), shell, auto_cel: false };
    for decl in &program.types {
        match decl {
            TypeDecl::Struct(s) => {
                for field in &s.fields { scan_type(&field.ty, &mut record); }
            }
            TypeDecl::Enum(e) => {
                for v in &e.variants {
                    if let Some(ty) = &v.payload { scan_type(ty, &mut record); }
                }
            }
        }
    }
    for alias in &program.aliases {
        scan_type(&alias.target, &mut record);
    }
    for imp in &program.impls {
        scan_type(&imp.for_type, &mut record);
        for m in &imp.methods { scan_function(m, &mut record); }
    }
    for item in &program.items {
        match item {
            Item::Function(f) => scan_function(f, &mut record),
            Item::Actor(a) => {
                for p in &a.params { scan_type(&p.ty, &mut record); }
                for f in &a.state {
                    scan_type(&f.ty, &mut record);
                    scan_expr(&f.initial, &mut record);
                }
                for h in &a.handlers { scan_function(h, &mut record); }
                for u in &a.upgrades {
                    for s in &u.body { scan_stmt(s, &mut record); }
                }
            }
        }
    }
    record.modules
}

// Names can designate a dotted module or an enum in that module. The caller
// resolves only prefixes that actually exist on the code path.
fn scan_qualified(name:&str,record:&mut References<'_>){
    let Some((owner,_))=name.rsplit_once("::") else{return;};
    if owner=="std"||owner.starts_with("std::"){return;}
    let mut prefix=String::new();
    for part in owner.split("::"){
        if !prefix.is_empty(){prefix.push('.');}
        prefix.push_str(part);record.add(&prefix);
    }
}
fn scan_type(ty: &Type, record: &mut References<'_>) {
    scan_qualified(&ty.name,record);
    for arg in &ty.arguments {
        scan_type(arg, record);
    }
}

fn scan_function(f: &Function, record: &mut References<'_>) {
    for p in &f.params { scan_type(&p.ty, record); }
    if let Some(out) = &f.output { scan_type(out, record); }
    for s in &f.body { scan_stmt(s, record); }
}

fn scan_stmt(stmt: &Statement, record: &mut References<'_>) {
    match stmt {
        Statement::Let { ty, value, .. } => {
            if let Some(t) = ty { scan_type(t, record); }
            scan_expr(value, record);
        }
        Statement::Return(expr) => {
            if let Some(e) = expr { scan_expr(e, record); }
        }
        Statement::Block(body) => {
            for s in body { scan_stmt(s, record); }
        }
        Statement::If { condition, then_body, else_body } => {
            scan_expr(condition, record);
            for s in then_body { scan_stmt(s, record); }
            for s in else_body { scan_stmt(s, record); }
        }
        Statement::While { condition, body } => {
            scan_expr(condition, record);
            for s in body { scan_stmt(s, record); }
        }
        Statement::For { iterable, body, .. } => {
            scan_expr(iterable, record);
            for s in body { scan_stmt(s, record); }
        }
        Statement::Match { scrutinee, arms } => {
            scan_expr(scrutinee, record);
            for arm in arms { scan_arm(arm, record); }
        }
        Statement::Expr(e) => scan_expr(e, record),
        Statement::Break | Statement::Continue => {}
    }
}

fn scan_arm(arm: &MatchArm, record: &mut References<'_>) {
    if let Pattern::Variant { name, .. } = &arm.pattern {
        scan_qualified(name,record);
    }
    for s in &arm.body { scan_stmt(s, record); }
}

fn scan_expr(expr: &Expr, record: &mut References<'_>) {
    match expr {
        Expr::Variable(name) => {
            scan_qualified(name,record);
        }
        Expr::Field { base, .. } => {
            if let Expr::Variable(mod_name) = base.as_ref() {
                record.add(mod_name);
            } else {
                scan_expr(base, record);
            }
        }
        Expr::Call { callee, arguments } => {
            if let Expr::Variable(name) = callee.as_ref() {
                if !name.contains(':') && !record.locals.contains(name.as_str()) && is_auto_cel_func(name) {
                    record.auto_cel = true;
                }
            }
            // A dotted callee contains nested Field nodes. Resolve its entire
            // module prefix, including bundled libraries with canonical names.
            if record.shell {
                match callee.as_ref() {
                    Expr::Field { base, .. } if matches!(base.as_ref(), Expr::Field { .. }) => {
                        if let Some(parts) = super::segments(base) { record.add(&parts.join(".")); }
                    }
                    Expr::Variable(name) if name.starts_with("std::") &&
                        !celc_parser::runtime_primitives::is_builtin(name) &&
                        celc_parser::value_builtins::ValueBuiltin::from_name(name).is_none() &&
                        name != "std::debug::stacktrace" => {
                        if let Some((owner, _)) = name.rsplit_once("::") { record.add(&owner.replace("::", ".")); }
                    }
                    _ => {}
                }
            }
            scan_expr(callee, record);
            for a in arguments { scan_expr(a, record); }
        }
        Expr::Binary { left, right, .. } => { scan_expr(left, record); scan_expr(right, record); }
        Expr::Unary { operand, .. } | Expr::Group(operand) => {
            scan_expr(operand, record);
        }
        Expr::Typed { ty, expression } => {
            scan_type(ty, record);
            scan_expr(expression, record);
        }
        Expr::Record { name, fields } => {
            scan_qualified(name,record);
            for (_, v) in fields { scan_expr(v, record); }
        }
        Expr::Array(items) => {
            for item in items { scan_expr(item, record); }
        }
        Expr::Index { base, index } => {
            scan_expr(base, record);
            scan_expr(index, record);
        }
        Expr::Slice { base, start, end } => {
            scan_expr(base, record);
            if let Some(s) = start { scan_expr(s, record); }
            if let Some(e) = end { scan_expr(e, record); }
        }
        Expr::Case { scrutinee, arms } => {
            scan_expr(scrutinee, record);
            for arm in arms { scan_arm(arm, record); }
        }
        Expr::Try(t) => {
            celc_parser::ast_walk::visit_children(expr, &mut |child| scan_expr(child, record));
            let _ = t;
        }
        Expr::MapLiteral(_) | Expr::BinaryLiteral(_) | Expr::Comprehension { .. } => {
            for child in celc_parser::comprehension::children(expr) {
                scan_expr(child, record);
            }
        }
        _ => {}
    }
}

pub(super) fn declared_module_header(source: &str) -> Option<&str> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        i = 3;
    }
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        break;
    }
    let tail = &source[i..];
    let rest = tail.strip_prefix("module")?;
    if !rest.as_bytes().first().is_some_and(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| c == '.' || c == ';' || c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let name = &rest[..end];
    (!name.is_empty()).then_some(name)
}

const AUTO_CEL_FUNCS: &[&str] = &[
    "hd", "tl", "length", "reverse", "append", "member",
    "max", "min", "abs",
    "atom_to_string", "string_to_atom", "string_to_existing_atom", "atom_count", "schedulers",
    "integer_to_string", "u64_to_string", "float_to_string", "bool_to_string",
    "string_to_integer", "string_to_float",
];

fn is_auto_cel_func(name: &str) -> bool {
    AUTO_CEL_FUNCS.contains(&name)
}

pub(super) fn references_auto_cel(program: &Program) -> bool {
    let mut locals: HashSet<&str> = HashSet::new();
    for item in &program.items {
        match item {
            Item::Function(f) => { locals.insert(f.name.as_str()); }
            Item::Actor(a) => { locals.insert(a.name.as_str()); }
        }
    }
    let mut record = References { locals, modules: Vec::new(), seen: HashSet::new(), shell: false, auto_cel: false };
    for imp in &program.impls {
        for m in &imp.methods { scan_function(m, &mut record); }
    }
    for item in &program.items {
        match item {
            Item::Function(f) => scan_function(f, &mut record),
            Item::Actor(a) => {
                for h in &a.handlers {
                    for s in &h.body { scan_stmt(s, &mut record); }
                }
            }
        }
    }
    record.auto_cel
}
