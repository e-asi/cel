//! Shared synchronous compilation for the compiler and runtime commands.
use std::fs;
use std::path::Path;

use celc_parser::Program;

fn offset_to_line_col(source: &str, byte_offset: usize) -> (usize, usize) {
    let mut start = byte_offset.min(source.len());
    while !source.is_char_boundary(start) {
        start -= 1;
    }
    let prefix = &source[..start];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, col)
}

pub fn parse_program_text(source: &str, path: &Path) -> Result<Program, String> {
    celc_parser::parse_file(source, path).map_err(|errors| {
        errors
            .iter()
            .map(|error| {
                let (line, col) = offset_to_line_col(source, error.span.start);
                format!(
                    "{}:{}:{}: parse error: {}",
                    path.display(),
                    line,
                    col,
                    error.message
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

pub fn parsed_program(path: &Path) -> Result<Program, String> {
    let source =
        fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    parse_program_text(&source, path)
}

pub fn check_program(parsed: Program) -> Result<Program, String> {
    if parsed.items.iter().all(|item| matches!(item, celc_parser::Item::Function(f) if !f.is_async)) {
        return cel_eval::prepare_native_program(parsed).map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|d| match d.location {
                    Some(loc) => format!("{}:{}: {}: {}", loc.line, loc.column, d.code, d.message),
                    None => format!("{}: {}", d.code, d.message),
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
    }
    let ast = celc_mir::monomorphize::specialize(&parsed)
        .map_err(|error| format!("generic specialization: {}", error.0))?;
    let mut diagnostics: Vec<_> = celc_hir::check(&ast)
        .into_iter()
        .map(|d| match d.format_location() {
            Some(loc) => format!("{loc}: {}: {}", d.code, d.message),
            None => format!("{}: {}", d.code, d.message),
        })
        .collect();
    diagnostics.extend(
        celc_effects::check(&ast)
            .into_iter()
            .map(|d| format!("{}: {}", d.code, d.message)),
    );
    diagnostics.extend(
        celc_ownership::check(&ast)
            .into_iter()
            .map(|d| format!("{}: {}", d.code, d.message)),
    );
    if diagnostics.is_empty() {
        Ok(ast)
    } else {
        Err(diagnostics.join("\n"))
    }
}

pub fn program(path: &Path) -> Result<Program, String> {
    let linked = celc_project::link_standard_imports(parsed_program(path)?)
        .map_err(|error| format!("module import/link: {}", error.0))?;
    check_program(linked)
}

pub fn project_program(root: &Path, entry: &str) -> Result<Program, String> {
    let mut cfg = celc_project::config::ProjectConfig::load(root)?;
    if cfg.config_source.is_some() {
        cfg.entry = entry.to_owned();
        celc_project::deps::ensure_deps(&cfg)?;
        return check_program(celc_project::bundle::link_project_for_native(&cfg)?);
    }
    let linked = celc_project::load(root, entry)
        .map_err(|error| format!("module import/link: {}", error.0))?;
    check_program(linked)
}

pub const BUILD_USAGE: &str = "  cel emit-mir FILE.cer";

pub fn synchronous_mir(ast: &Program) -> Result<String, String> {
    let scalar = Program {
        aliases: Vec::new(),
        traits: Vec::new(),
        impls: Vec::new(),
        types: ast.types.clone(),
        module: ast.module.clone(),
        imports: ast.imports.clone(),
        items: ast
            .items
            .iter()
            .filter(|item| matches!(item, celc_parser::Item::Function(f) if !f.is_async))
            .cloned()
            .collect(),
        spans: ast.spans.clone(),
    };
    if scalar.items.is_empty() {
        return Err("no synchronous functions".into());
    }
    if celc_mir::needs_recursive_values(&scalar) {
        return celc_mir::nested::lower(&scalar)
            .map_err(|e| e.0)
            .map(|functions| functions.iter().map(|f| format!("{f:#?}\n")).collect());
    }
    let tagged = scalar.items.iter().any(|item| {
        matches!(
            item,
            celc_parser::Item::Function(f)
                if f.output
                    .as_ref()
                    .is_some_and(|t| matches!(t.name.as_str(), "Option" | "Result"))
                    || f.params
                        .iter()
                        .any(|p| matches!(p.ty.name.as_str(), "Option" | "Result"))
        )
    });
    if tagged {
        celc_mir::tagged::lower(&scalar)
            .map_err(|e| e.0)
            .map(|functions| functions.iter().map(|f| format!("{f:#?}\n")).collect())
    } else {
        celc_mir::lower_functions(&scalar)
            .map_err(|e| e.message)
            .map(|functions| functions.iter().map(|f| format!("{f:#?}\n")).collect())
    }
}

pub fn emit_cli(args: &[String]) -> Result<(), String> {
    match args {
        [command, input] if command == "emit-mir" => {
            let ast = program(Path::new(input))?;
            print!("{}", synchronous_mir(&ast)?);
            Ok(())
        }
        _ => Err(format!("Usage:\n{BUILD_USAGE}")),
    }
}
