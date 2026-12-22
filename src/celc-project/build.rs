use std::{
    env, fs,
    path::{Path, PathBuf},
};

use celc_parser::ccm_codec::{encode_ccm2, fnv1a64, Ccm2EncodeInput};
use celc_parser::MacroDefinitions;

fn precompile_std_ccm(module_key: &str, source_path: &Path, source: &str, out_file: &Path) {
    let virtual_path = PathBuf::from(format!("{}.cer", module_key.replace('.', "/")));
    let program = celc_parser::parse_module_file(source, &virtual_path).unwrap_or_else(|errs| {
        let joined = errs
            .into_iter()
            .map(|e| format!("{}..{}: {}", e.span.start, e.span.end, e.message))
            .collect::<Vec<_>>()
            .join("\n");
        panic!("failed to precompile {} ({}):\n{}", module_key, source_path.display(), joined);
    });
    let empty_macros = MacroDefinitions::default();
    let (bytes, _) = encode_ccm2(&Ccm2EncodeInput {
        module_name: module_key,
        program: &program,
        exported_macros: &empty_macros,
        macro_refs: &[],
        referenced_modules: &[],
        artifact_info_json: "",
        source_digest64: fnv1a64(source.as_bytes()),
        deterministic: true,
        include_line_table: true,
        include_debug_locals: false,
        strip_private_symbols: false,
        embedded_source: None,
    });
    fs::write(out_file, bytes).expect("write precompiled std .ccm");
}

fn main() {
    println!(
        "cargo:rustc-env=CEL_OBSERVER_TARGET={}",
        env::var("TARGET").expect("Cargo target triple")
    );
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let std_ccm_dir = out_dir.join("std_ccm2");
    fs::create_dir_all(&std_ccm_dir).expect("create OUT_DIR/std_ccm2");

    // 1. Precompile Observer frontend asset module (`std.observer_assets`)
    let file = "assets/observer.html";
    println!("cargo:rerun-if-changed={file}");
    let html = fs::read_to_string(file).expect("read Observer frontend");
    let mut literal = String::with_capacity(html.len() + 256);
    for c in html.chars() {
        match c {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            '\n' => literal.push_str("\\n"),
            '\r' => {}
            '\t' => literal.push_str("\\t"),
            c => literal.push(c),
        }
    }
    let observer_cer =
        format!("module std_observer_assets; pub fn page()->String{{return \"{literal}\";}}");
    let observer_cer_path = out_dir.join("observer_assets.cer");
    fs::write(&observer_cer_path, &observer_cer).expect("emit Observer .cer module");
    precompile_std_ccm(
        "std.observer_assets",
        &observer_cer_path,
        &observer_cer,
        &std_ccm_dir.join("observer_assets.ccm"),
    );

    // 2. Precompile all core `stdlib/std/*.cer` modules into `CCM2` binary artifacts
    let std_src_dir = Path::new("../../stdlib/std");
    println!("cargo:rerun-if-changed={}", std_src_dir.display());
    for entry in fs::read_dir(std_src_dir).expect("read stdlib/std directory") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("cer") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("valid UTF-8 std stem");
        let source = fs::read_to_string(&path).expect("read stdlib .cer file");
        let module_key = format!("std.{stem}");
        let out_ccm = std_ccm_dir.join(format!("{stem}.ccm"));
        precompile_std_ccm(&module_key, &path, &source, &out_ccm);
    }
}
