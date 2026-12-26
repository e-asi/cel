use cel_nested_vm::eval::{Engine, Options, Program};
use celc_mir::sum_layout::Value;

#[test]
fn public_term_wire_roundtrip_runs_in_mir_and_cranelift() {
    let source = include_str!("../../../examples/native-checks/term-wire.cer");
    let run = cel_eval::evaluate(source, cel_eval::Mode::Program, Options::default())
        .expect("type-check public term module");
    assert_eq!(run.outcome.reply, Some(Value::I64(0)), "{:?}", run.outcome);
    let ast = celc_project::link_standard_imports(celc_parser::parse(source).unwrap()).unwrap();
    let ast = celc_async_mir::callables::prepare_synchronous(&ast).unwrap();
    let functions = celc_mir::nested::lower(&ast).unwrap();
    // The linker canonicalizes std_term to std.term and length-prefixes
    // module components (3_std_4_term_), not the old std_term__ suffix.
    // Select the exact canonical exports rather than arbitrary suffix
    // matches. A missing or duplicate codec is still a hard test failure.
    const ENCODE: &str = "__cel_mod_3_std_4_term__term_to_binary";
    const DECODE: &str = "__cel_mod_3_std_4_term__binary_to_term";
    const DECODE_WITH_ATOMS: &str =
        "__cel_mod_3_std_4_term__binary_to_term_with_atoms";
    let public_codecs = [ENCODE, DECODE, DECODE_WITH_ATOMS];
    for entry in public_codecs {
        assert_eq!(
            functions.iter().filter(|f| f.name == entry).count(),
            1,
            "expected exactly one canonical public codec {entry}; available functions: {:?}",
            functions.iter().map(|f| f.name.as_str()).collect::<Vec<_>>()
        );
    }
    let program = Program::new(functions).unwrap();
    for entry in public_codecs {
        assert!(program.supports_cranelift_jit(entry), "{entry}");
        if entry == DECODE {
            let direct = program.run_with_engine(
                entry,
                &[Value::Bytes(b"UCT\x01\0".to_vec().into())],
                Options::default(),
                Engine::CraneliftJit,
            );
            assert_eq!(direct.stats.backend, "cranelift-jit");
            assert_eq!(
                direct.reply,
                Some(Value::Ok(Box::new(Value::Variant {
                    tag: 0,
                    payload: None
                })))
            );
        }
        if entry == ENCODE {
            // No child is decodable. The container's minimum node count must
            // reject it before unboxing children or collecting all Map keys.
            let invalid_child = Value::Record(vec![Value::Bytes(Vec::new().into())]);
            let too_many = Value::Vector {
                elements: vec![invalid_child.clone(); 4096].into(),
                capacity: 4096,
            };
            let entries = (0..2048)
                .map(|i| (Value::Atom(format!("k{i}").into()), invalid_child.clone()))
                .collect();
            for (tag, payload) in [
                (8, too_many.clone()),
                (9, too_many),
                (10, Value::Map(entries)),
            ] {
                let term = Value::Variant {
                    tag,
                    payload: Some(Box::new(payload)),
                };
                for engine in [Engine::Mir, Engine::CraneliftJit] {
                    let direct = program.run_with_engine(
                        entry,
                        std::slice::from_ref(&term),
                        Options::default(),
                        engine,
                    );
                    assert_eq!(
                        direct.reply,
                        Some(Value::Err(Box::new(Value::Text(
                            "portable carrier byte limit/header mismatch".into()
                        ))))
                    );
                    if engine == Engine::CraneliftJit {
                        assert_eq!(direct.stats.backend, "cranelift-jit");
                    }
                }
            }
        } else {
            // Map{'ok' => List[Tuple[Nil, Binary(00 ff)]]} exercises multiple
            // arena lifetimes, both directions and the atom-allowlist entry.
            let wire = Value::Bytes(b"UCT\x01\x0a\x01\0\0\0\x05\x02\0\0\0ok\x08\x01\0\0\0\x09\x02\0\0\0\0\x07\x02\0\0\0\0\xff".to_vec().into());
            let mut args = vec![wire.clone()];
            if entry == DECODE_WITH_ATOMS {
                args.push(Value::Vector {
                    elements: Default::default(),
                    capacity: 0,
                });
            }
            for producer in [Engine::Mir, Engine::CraneliftJit] {
                let out = program.run_with_engine(entry, &args, Options::default(), producer);
                if producer == Engine::CraneliftJit {
                    assert_eq!(out.stats.backend, "cranelift-jit");
                }
                let Some(Value::Ok(term)) = out.reply else {
                    panic!("{out:?}");
                };
                for consumer in [Engine::CraneliftJit, Engine::Mir] {
                    let encoded = program.run_with_engine(
                        ENCODE,
                        std::slice::from_ref(&term),
                        Options::default(),
                        consumer,
                    );
                    if consumer == Engine::CraneliftJit {
                        assert_eq!(encoded.stats.backend, "cranelift-jit");
                    }
                    assert_eq!(
                        encoded.reply,
                        Some(Value::Ok(Box::new(wire.clone()))),
                        "{encoded:?}"
                    );
                }
            }
        }
    }
    for engine in [Engine::Mir, Engine::CraneliftJit] {
        let result = program.run_with_engine("main", &[], Options::default(), engine);
        assert_eq!(result.error, None);
        if engine == Engine::CraneliftJit {
            assert_eq!(result.stats.backend, "cranelift-jit");
        }
        assert_eq!(result.reply, Some(Value::I64(0)));
    }
}

#[test]
fn packed_nil_nodes_respect_decode_memory_limits() {
    let source = r#"count(bytes: Binary): u64 ->
        allowed: Vec<atom> = vec_new(),
        return case std::term::decode_tokens(bytes, allowed) of
            Ok(nodes) -> len(nodes); Err(_) -> 0 end
    ."#;
    let ast = celc_parser::parse(source).unwrap();
    let program = Program::new(celc_mir::nested::lower(&ast).unwrap()).unwrap();
    let mut bytes = b"UCT\x01\x08".to_vec();
    bytes.extend(256u32.to_le_bytes());
    bytes.resize(bytes.len() + 256, 0);
    let args = [Value::Bytes(bytes.into())];
    for engine in [Engine::Mir, Engine::CraneliftJit] {
        let ok = program.run_with_engine("count", &args, Options::default(), engine);
        assert_eq!(ok.reply, Some(Value::U64(257)));
        if engine == Engine::CraneliftJit {
            assert_eq!(ok.stats.backend, "cranelift-jit");
        }
        let limited = Options {
            max_memory_bytes: 80 * 1024,
            ..Options::default()
        };
        let out = program.run_with_engine("count", &args, limited, engine);
        assert_eq!(
            out.error,
            Some(cel_nested_vm::eval::Error::MemoryExceeded)
        );
    }
}
