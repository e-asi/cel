use std::fs;
use std::path::{Path, PathBuf};

use celc_mir::borrow_shadow::{check_functions, BorrowDiagnosticKind};
use celc_mir::nested;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn collect_cer_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_cer_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("cer") {
            out.push(path);
        }
    }
}

#[test]
fn shadow_checker_corpus_zero_false_positives_on_valid_lowered_cer() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_cer_files(&root.join("examples"), &mut files);
    collect_cer_files(&root.join("tests/stdlib"), &mut files);
    assert!(!files.is_empty(), "expected .cer corpus files");

    let mut lowered_files = 0usize;
    let mut total_functions = 0usize;
    let mut total_non_copy_regs = 0usize;
    let mut all_diagnostics = Vec::new();

    for path in &files {
        let Ok(source) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(program) = celc_parser::parse(&source) else {
            continue;
        };
        let program = celc_mir::monomorphize::specialize(&program).unwrap_or(program);
        let Ok(functions) = nested::lower(&program) else {
            continue;
        };
        lowered_files += 1;
        let report = check_functions(&functions);
        total_functions += report.functions_checked;
        total_non_copy_regs += report.non_copy_registers;
        for diag in report.diagnostics {
            all_diagnostics.push((path.clone(), diag));
        }
    }

    eprintln!(
        "borrow_shadow corpus: scanned {} .cer files, lowered {} files, checked {} MIR functions, {} non-Copy regs, {} diagnostics",
        files.len(),
        lowered_files,
        total_functions,
        total_non_copy_regs,
        all_diagnostics.len()
    );
    assert!(
        lowered_files >= 10 && total_functions >= 20,
        "corpus coverage too small: lowered {lowered_files} files, {total_functions} functions"
    );
    if !all_diagnostics.is_empty() {
        for (path, diag) in all_diagnostics.iter().take(20) {
            eprintln!("  [{}] {:?}: {}", path.display(), diag.kind, diag.message);
        }
    }
    assert!(
        all_diagnostics.is_empty(),
        "shadow checker reported {} false positives on valid lowered corpus",
        all_diagnostics.len()
    );
}

#[test]
fn shadow_checker_end_to_end_lowered_cer_positive_and_negative() {
    // Valid .cer program with Vec/String/Map mutations, loops, clones, read-only borrows, and consuming moves.
    let valid_src = r#"
inspect(s: String) -> u64 {
    return len(s);
}
inspect_two(a: String, b: String) -> u64 {
    return len(a) + len(b);
}
consume(s: String) -> u64 {
    v: Vec<String> = vec_new();
    vec_push(v, s);
    return len(v);
}
main() -> u64 {
    v: Vec<i64> = vec_new();
    i: i64 = 0;
    while i < 5 {
        vec_push(v, i),
        i = i + 1
    }
    s: String = "hello";
    r1: u64 = inspect(s);
    r2: u64 = inspect_two(s, s);
    s2: String = clone(s);
    a: u64 = consume(s2);
    b: u64 = len(s);
    c: u64 = len(v);
    return r1 + r2 + a + b + c;
}
"#;
    let ast = celc_parser::parse(valid_src).expect("parse valid");
    let funcs = nested::lower(&ast).expect("lower valid");
    let report = check_functions(&funcs);
    assert!(
        report.diagnostics.is_empty(),
        "unexpected diagnostics on valid program: {:?}",
        report.diagnostics
    );

    // Invalid .cer program that lowers to MIR with a genuine use-after-move of String.
    let invalid_src = r#"
consume(s: String) -> u64 {
    v: Vec<String> = vec_new();
    vec_push(v, s);
    return len(v);
}
main() -> u64 {
    s: String = "moved";
    a: u64 = consume(s);
    b: u64 = len(s);
    return a + b;
}
"#;
    let ast = celc_parser::parse(invalid_src).expect("parse invalid");
    let funcs = nested::lower(&ast).expect("lower invalid");
    let report = check_functions(&funcs);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == BorrowDiagnosticKind::UseAfterMove && d.function == "main"),
        "expected UseAfterMove diagnostic on lowered MIR, got: {:?}",
        report.diagnostics
    );
}

#[test]
fn shadow_checker_detects_branch_loop_and_double_move_on_lowered_cer() {
    // 1. Conditional branch move followed by use at join.
    let branch_src = r#"
consume(s: String) -> u64 {
    v: Vec<String> = vec_new();
    vec_push(v, s);
    return len(v);
}
main(flag: bool) -> u64 {
    s: String = "branch";
    if flag -> begin
        _ = consume(s);
    end end
    return len(s);
}
"#;
    let ast = celc_parser::parse(branch_src).expect("parse branch");
    let funcs = nested::lower(&ast).expect("lower branch");
    let report = check_functions(&funcs);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == BorrowDiagnosticKind::UseAfterMove && d.function == "main"),
        "expected UseAfterMove after conditional branch move, got: {:?}",
        report.diagnostics
    );

    // 2. Move of outer String inside a loop body.
    let loop_src = r#"
consume(s: String) -> u64 {
    v: Vec<String> = vec_new();
    vec_push(v, s);
    return len(v);
}
main(n: i64) -> u64 {
    s: String = "loop";
    i: i64 = 0;
    acc: u64 = 0;
    while i < n {
        acc += consume(s),
        i += 1
    }
    return acc;
}
"#;
    let ast = celc_parser::parse(loop_src).expect("parse loop");
    let funcs = nested::lower(&ast).expect("lower loop");
    let report = check_functions(&funcs);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == BorrowDiagnosticKind::DoubleMove && d.function == "main"),
        "expected DoubleMove inside loop body, got: {:?}",
        report.diagnostics
    );

    // 3. Double move of the same String in a single consuming call.
    let dbl_src = r#"
take_two(a: String, b: String) -> u64 {
    v: Vec<String> = vec_new();
    vec_push(v, a);
    vec_push(v, b);
    return len(v);
}
main() -> u64 {
    s: String = "dup";
    return take_two(s, s);
}
"#;
    let ast = celc_parser::parse(dbl_src).expect("parse dup");
    let funcs = nested::lower(&ast).expect("lower dup");
    let report = check_functions(&funcs);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == BorrowDiagnosticKind::DoubleMove && d.function == "main"),
        "expected DoubleMove in same call, got: {:?}",
        report.diagnostics
    );
}
