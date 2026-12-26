use super::*;

#[derive(Clone, Debug)]
pub(super) enum ExportEntry {
    Function { name: String, arity: usize, span: Range<usize> },
    Symbol { name: String, span: Range<usize> },
    Macro { name: String, arity: Option<usize>, span: Range<usize> },
}

#[derive(Default)]
pub(super) struct ExportSpec {
    pub export_all: bool,
    pub has_explicit_export: bool,
    pub entries: Vec<ExportEntry>,
}

impl Parser<'_> {
    /// True when `.` at `self.pos` is an internal segment separator inside a
    /// dotted module path (`module app.math.` / `import std.ets.`) rather than
    /// the terminating `.` of the declaration.
    pub(super) fn continues_dotted_module_path(&self) -> bool {
        let Some(dot) = self.tokens.get(self.pos) else { return false; };
        if !matches!(dot.kind, Kind::Symbol(".")) {
            return false;
        }
        let Some(next) = self.tokens.get(self.pos + 1) else { return false; };
        if dot.span.end != next.span.start {
            return false;
        }
        let Kind::Ident(seg) = &next.kind else { return false; };
        if matches!(seg.as_str(), "export_all" | "break" | "continue" | "for" | "in") {
            return false;
        }
        matches!(self.tokens.get(self.pos + 2).map(|t| &t.kind), Some(Kind::Symbol("." | ";")))
    }

    pub(super) fn starts_export_directive(&self) -> bool {
        matches!(
            (self.tokens.get(self.pos).map(|t| &t.kind), self.tokens.get(self.pos + 1).map(|t| &t.kind)),
            (Some(Kind::Ident(word)), Some(Kind::Symbol("["))) if word == "export"
        ) || matches!(
            (self.tokens.get(self.pos).map(|t| &t.kind), self.tokens.get(self.pos + 1).map(|t| &t.kind)),
            (Some(Kind::Ident(word)), Some(Kind::Symbol("." | ";"))) if word == "export_all"
        )
    }

    pub(super) fn parse_export_directive(&mut self, spec: &mut ExportSpec) -> Result<(), Diagnostic> {
        if self.eat("export_all") {
            self.expect_decl_period("export_all")?;
            spec.export_all = true;
            return Ok(());
        }
        self.expect("export")?;
        self.expect("[")?;
        spec.has_explicit_export = true;
        if !self.at("]") {
            loop {
                let start = self.current().span.start;
                if self.eat("?") {
                    let name = self.name()?;
                    let arity = if self.eat("/") {
                        Some(self.export_arity()?)
                    } else {
                        None
                    };
                    let end = self.tokens[self.pos.saturating_sub(1)].span.end;
                    spec.entries.push(ExportEntry::Macro { name, arity, span: start..end });
                } else {
                    let name = self.name()?;
                    if self.eat("/") {
                        let arity = self.export_arity()?;
                        let end = self.tokens[self.pos.saturating_sub(1)].span.end;
                        spec.entries.push(ExportEntry::Function { name, arity, span: start..end });
                    } else {
                        let end = self.tokens[self.pos.saturating_sub(1)].span.end;
                        spec.entries.push(ExportEntry::Symbol { name, span: start..end });
                    }
                }
                if !self.eat(",") { break; }
                if self.at("]") { break; }
            }
        }
        self.expect("]")?;
        self.expect_decl_period("export list")?;
        Ok(())
    }

    fn export_arity(&mut self) -> Result<usize, Diagnostic> {
        let token = self.current().clone();
        match token.kind {
            Kind::Integer(n) if n >= 0 => { self.advance(); Ok(n as usize) }
            Kind::UnsignedInteger(n) => { self.advance(); Ok(n as usize) }
            _ => self.fail("expected non-negative integer arity after '/'"),
        }
    }

    pub(super) fn apply_exports(
        &mut self,
        spec: &ExportSpec,
        items: &mut [Item],
        types: &mut [TypeDecl],
    ) {
        if spec.export_all {
            self.macros.definitions.mark_all_exported();
            return;
        }
        if !spec.has_explicit_export {
            return;
        }
        for item in items.iter_mut() {
            if let Item::Function(function) = item {
                function.public = false;
            }
        }
        for decl in types.iter_mut() {
            match decl {
                TypeDecl::Struct(s) => s.public = false,
                TypeDecl::Enum(e) => e.public = false,
            }
        }
        for alias in self.aliases.iter_mut() {
            alias.public = false;
        }
        for entry in &spec.entries {
            match entry {
                ExportEntry::Function { name, arity, span } => {
                    let mut matched = false;
                    for item in items.iter_mut() {
                        if let Item::Function(function) = item {
                            if function.name == *name && function.params.len() == *arity {
                                function.public = true;
                                matched = true;
                                break;
                            }
                        }
                    }
                    if !matched {
                        self.diagnostics.push(Diagnostic {
                            span: span.clone(),
                            message: format!("exported function {name}/{arity} is not defined"),
                        });
                    }
                }
                ExportEntry::Symbol { name, span } => {
                    let mut matched = false;
                    for decl in types.iter_mut() {
                        match decl {
                            TypeDecl::Struct(s) if s.name == *name => { s.public = true; matched = true; }
                            TypeDecl::Enum(e) if e.name == *name => { e.public = true; matched = true; }
                            _ => {}
                        }
                    }
                    for alias in self.aliases.iter_mut() {
                        if alias.name == *name { alias.public = true; matched = true; }
                    }
                    for item in items.iter_mut() {
                        match item {
                            Item::Function(f) if constant_name(&f.name) == Some(name.as_str()) => {
                                f.public = true;
                                matched = true;
                            }
                            Item::Actor(a) if a.name == *name => {
                                matched = true;
                            }
                            _ => {}
                        }
                    }
                    if !matched {
                        self.diagnostics.push(Diagnostic {
                            span: span.clone(),
                            message: format!("exported symbol {name} is not defined"),
                        });
                    }
                }
                ExportEntry::Macro { name, arity, span } => {
                    if !self.macros.definitions.mark_exported(name, *arity) {
                        let suffix = arity.map_or_else(String::new, |n| format!("/{n}"));
                        self.diagnostics.push(Diagnostic {
                            span: span.clone(),
                            message: format!("exported macro ?{name}{suffix} is not defined"),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_source, Item, MacroDefinitions, SourceContext, TypeDecl};

    fn parse_with_macros(source: &str) -> Result<(super::super::Program, MacroDefinitions), Vec<super::super::Diagnostic>> {
        let context = SourceContext { file: "math.cer", synthetic_prefix_bytes: 0, snippet: false };
        parse_source(source, context, &[], &MacroDefinitions::default())
    }

    #[test]
    fn module_dot_and_explicit_export_list_control_visibility() {
        let source = r#"
module math.
export [add/2, Point, ?DOUBLE/1].

-define(DOUBLE(X), (X) * 2).
-define(SECRET, 99).

struct Point { x: i64, y: i64 }
struct Hidden { v: i64 }

add(a: i64, b: i64): i64 -> a + b.
helper(a: i64): i64 -> ?DOUBLE(a).
"#;
        let (program, macros) = parse_with_macros(source).expect("module. and export [...]. should parse");
        assert_eq!(program.module.as_deref(), Some("math"));
        let add = program.items.iter().find_map(|i| match i { Item::Function(f) if f.name == "add" => Some(f), _ => None }).unwrap();
        let helper = program.items.iter().find_map(|i| match i { Item::Function(f) if f.name == "helper" => Some(f), _ => None }).unwrap();
        assert!(add.public);
        assert!(!helper.public);
        let point_pub = program.types.iter().any(|t| matches!(t, TypeDecl::Struct(s) if s.name == "Point" && s.public));
        let hidden_pub = program.types.iter().any(|t| matches!(t, TypeDecl::Struct(s) if s.name == "Hidden" && s.public));
        assert!(point_pub);
        assert!(!hidden_pub);
        assert!(macros.is_exported("DOUBLE", Some(1)));
        assert!(!macros.is_exported("SECRET", None));
    }

    #[test]
    fn export_all_exports_everything_and_missing_export_fails() {
        let all_src = r#"
module util.
export_all.
-define(TAG, 'ok').
f(x: i64): i64 -> x + 1.
"#;
        let (program, macros) = parse_with_macros(all_src).expect("export_all. should parse");
        assert_eq!(program.module.as_deref(), Some("util"));
        let f = program.items.iter().find_map(|i| match i { Item::Function(f) if f.name == "f" => Some(f), _ => None }).unwrap();
        assert!(f.public);
        assert!(macros.is_exported("TAG", None));

        let bad_arity = r#"
module util.
export [f/2].
f(x: i64): i64 -> x + 1.
"#;
        let err = parse_with_macros(bad_arity).expect_err("wrong arity in export must fail");
        assert!(err.iter().any(|d| d.message.contains("exported function f/2 is not defined")));
    }
}
