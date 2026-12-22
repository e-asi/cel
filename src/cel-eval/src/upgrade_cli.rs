//! Unified hot-upgrade workflow (`cel upgrade`):
//! 1. Reads `cel.config` / `uMakefile`, auto-fetches deps and compiles project.
//! 2. Checks Actor `code_change` compatibility against previous release snapshot
//!    (or `--from OLD_DIR_OR_FILE`).
//! 3. Auto-advances monotonic anti-replay counter via durable `CounterStore`.
//! 4. Signs a verified `cel-source-v1` Ed25519 `.arb` bundle (supports `--key`
//!    or `--dev-key` for local development).
//! 5. Optionally pushes the signed bundle to running nodes via `--batch BATCH.conf`.
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use ed25519_dalek::SigningKey;
use cel_arb::{sign, verify, Bundle, Entry};
use celc_parser::{Item, Program};
use celc_project::bundle::compile_project_checked;
use celc_project::config::ProjectConfig;
use crate::release_journal::{atomic_write, atomic_write_private, CounterStore};

pub fn run(args: &[String]) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    match run_inner(args, json) {
        Ok(()) => 0,
        Err(msg) => {
            if json {
                let esc = msg.replace('\\', "\\\\").replace('"', "\\\"");
                println!("{{\"ok\":false,\"command\":\"upgrade\",\"error\":\"{esc}\"}}");
            } else {
                eprintln!("upgrade error: {msg}");
            }
            1
        }
    }
}

struct UpgradeArgs {
    dir: PathBuf,
    from: Option<PathBuf>,
    key_file: Option<PathBuf>,
    key_id: String,
    dev_key: bool,
    explicit_counter: Option<u64>,
    output: Option<PathBuf>,
    batch: Option<PathBuf>,
    check_only: bool,
}

fn parse_args(args: &[String]) -> Result<UpgradeArgs, String> {
    let mut out = UpgradeArgs {
        dir: PathBuf::from("."),
        from: None,
        key_file: None,
        key_id: "release".into(),
        dev_key: false,
        explicit_counter: None,
        output: None,
        batch: None,
        check_only: false,
    };
    let mut dir_set = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => i += 1,
            "--dev-key" => { out.dev_key = true; i += 1; }
            "--check" => { out.check_only = true; i += 1; }
            "--from" => {
                i += 1;
                out.from = Some(PathBuf::from(args.get(i).ok_or("--from requires a path")?));
                i += 1;
            }
            "--key" => {
                i += 1;
                out.key_file = Some(PathBuf::from(args.get(i).ok_or("--key requires a private key file")?));
                i += 1;
            }
            "--key-id" => {
                i += 1;
                out.key_id = args.get(i).ok_or("--key-id requires an identifier")?.clone();
                i += 1;
            }
            "--counter" => {
                i += 1;
                let raw = args.get(i).ok_or("--counter requires a positive integer")?;
                out.explicit_counter = Some(raw.parse::<u64>().map_err(|_| "invalid --counter")?);
                i += 1;
            }
            "--out" | "-o" => {
                i += 1;
                out.output = Some(PathBuf::from(args.get(i).ok_or("--out requires an output .cpr path")?));
                i += 1;
            }
            "--batch" => {
                i += 1;
                out.batch = Some(PathBuf::from(args.get(i).ok_or("--batch requires a BATCH.conf path")?));
                i += 1;
            }
            flag if flag.starts_with('-') => return Err(format!("unknown option: {flag}")),
            positional => {
                if dir_set {
                    return Err(format!("unexpected extra argument: {positional}"));
                }
                out.dir = PathBuf::from(positional);
                dir_set = true;
                i += 1;
            }
        }
    }
    Ok(out)
}

fn decode_hex_key(text: &str) -> Result<[u8; 32], String> {
    let trimmed = text.trim();
    if trimmed.len() != 64 {
        return Err("hex signing key must be 64 hex chars (32 bytes)".into());
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in trimmed.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(chunk).map_err(|e| e.to_string())?;
        out[idx] = u8::from_str_radix(s, 16).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

fn load_or_create_signing_key(
    release_dir: &Path,
    opts: &UpgradeArgs,
) -> Result<(SigningKey, PathBuf), String> {
    if let Some(key_path) = &opts.key_file {
        let raw = fs::read(key_path)
            .map_err(|e| format!("cannot read signing key {}: {e}", key_path.display()))?;
        let bytes: [u8; 32] = if raw.len() == 32 {
            raw.try_into().unwrap()
        } else {
            let text = std::str::from_utf8(&raw).map_err(|_| "invalid UTF-8 signing key")?;
            decode_hex_key(text)?
        };
        let signing = SigningKey::from_bytes(&bytes);
        let public = signing.verifying_key().to_bytes();
        let mut pub_path = key_path.with_extension("pub");
        if fs::read(&pub_path).ok().as_deref() != Some(&public) {
            let fingerprint: String = public.iter().map(|b| format!("{b:02x}")).collect();
            pub_path = release_dir.join(format!("{fingerprint}.pub"));
            atomic_write(&pub_path, &public)?;
        }
        return Ok((signing, pub_path));
    }
    if !opts.dev_key {
        return Err("missing signing key: pass --key KEY_FILE or --dev-key for local dev signing".into());
    }
    let key_path = release_dir.join("dev.key");
    let pub_path = release_dir.join("dev.pub");
    let signing = if key_path.is_file() {
        let raw = fs::read(&key_path).map_err(|e| format!("cannot read dev.key: {e}"))?;
        let bytes: [u8; 32] = raw.try_into().map_err(|_| "corrupted dev.key length")?;
        SigningKey::from_bytes(&bytes)
    } else {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| format!("cannot generate development signing key: {e}"))?;
        atomic_write_private(&key_path, &seed)?;
        SigningKey::from_bytes(&seed)
    };
    let public = signing.verifying_key().to_bytes();
    if fs::read(&pub_path).ok().as_deref() != Some(&public) {
        atomic_write(&pub_path, &public)?;
    }
    Ok((signing, pub_path))
}

fn check_actor_upgrades(
    prev_dir: &Path,
    new_modules: &BTreeMap<String, PathBuf>,
) -> Result<Vec<String>, String> {
    let mut checked = Vec::new();
    for (mod_name, new_path) in new_modules {
        let old_path = if prev_dir.is_file() {
            prev_dir.to_path_buf()
        } else {
            prev_dir.join(format!("{mod_name}.cer"))
        };
        if !old_path.is_file() {
            continue;
        }
        let old_src = fs::read_to_string(&old_path)
            .map_err(|e| format!("cannot read previous {}: {e}", old_path.display()))?;
        let new_src = fs::read_to_string(new_path)
            .map_err(|e| format!("cannot read {}: {e}", new_path.display()))?;
        let old_ast: Program = celc_parser::parse_file(&old_src, &old_path)
            .map_err(|errs| format!("previous {mod_name}: {}", errs[0].message))?;
        let new_ast: Program = celc_parser::parse_file(&new_src, new_path)
            .map_err(|errs| format!("{mod_name}: {}", errs[0].message))?;

        let old_actors: HashMap<&str, &celc_parser::Actor> = old_ast
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Actor(a) => Some((a.name.as_str(), a)),
                _ => None,
            })
            .collect();
        for item in &new_ast.items {
            let Item::Actor(new_actor) = item else { continue; };
            let Some(old_actor) = old_actors.get(new_actor.name.as_str()) else { continue; };
            let old_v = old_actor.state_version.unwrap_or(1);
            let new_v = new_actor.state_version.unwrap_or(1);
            if new_v < old_v {
                return Err(format!(
                    "actor {} version regression ({old_v} -> {new_v}); use a higher schema version for directed rollback",
                    new_actor.name
                ));
            }
            if new_v > old_v {
                let has_hook = new_actor
                    .upgrades
                    .iter()
                    .any(|u| u.from == old_v && u.to == new_v);
                if !has_hook {
                    return Err(format!(
                        "actor {} upgraded schema version {old_v} -> {new_v} without a matching `code_change({old_v}, old)` hook",
                        new_actor.name
                    ));
                }
                checked.push(format!("{}:v{old_v}->v{new_v}(code_change)", new_actor.name));
            } else if old_actor.state.len() != new_actor.state.len()
                || old_actor
                    .state
                    .iter()
                    .zip(new_actor.state.iter())
                    .any(|(a, b)| a.id != b.id || a.name != b.name || a.ty != b.ty)
            {
                return Err(format!(
                    "actor {} changed state layout without bumping `version` from {old_v}",
                    new_actor.name
                ));
            } else {
                checked.push(format!("{}:v{old_v}(same-schema)", new_actor.name));
            }
        }
    }
    Ok(checked)
}

fn run_inner(args: &[String], json: bool) -> Result<(), String> {
    let opts = parse_args(args)?;
    let cfg = ProjectConfig::load(&opts.dir)?;

    // 1. Auto-fetch deps & compile project incrementally.
    let _compiled = compile_project_checked(&cfg, crate::check_linked_jit)?;
    let discovered = cfg.discover_modules()?;

    // 2. Check Actor `code_change` compatibility against previous release snapshot (or `--from`).
    let release_dir = cfg.root.join("_build").join("releases");
    fs::create_dir_all(&release_dir)
        .map_err(|e| format!("cannot create {}: {e}", release_dir.display()))?;
    // OS-owned lock is released even if another tool invocation crashes.
    let release_lock = fs::OpenOptions::new().create(true).truncate(false).write(true)
        .open(release_dir.join("publish.lock")).map_err(|e| format!("open release lock: {e}"))?;
    release_lock.lock().map_err(|e| format!("lock release directory: {e}"))?;
    let mut counter_store = CounterStore::load_or_init(&release_dir, 1)?;
    let previous_revision = release_dir.join("snapshots").join(counter_store.floor().saturating_sub(1).to_string());
    let last_snapshot = release_dir.join("last");
    let compare_base = opts
        .from
        .as_deref()
        .or_else(|| previous_revision.is_dir().then_some(previous_revision.as_path()))
        .or_else(|| last_snapshot.is_dir().then_some(last_snapshot.as_path()));
    let checked_actors = if let Some(prev) = compare_base {
        check_actor_upgrades(prev, &discovered)?
    } else {
        Vec::new()
    };

    // Precompile all project modules into deterministic, SRCT-stripped CCM2 bytecode modules,
    // collecting private symbol mappings strictly for the local release snapshot archive.
    let release_compile_opts = celc_project::bundle::CompileOptions {
        force: true,
        deterministic: true,
        debug_info: false,
        strip_debug: false,
        embed_source: false,
        keep_private_names: false,
        emit_symbol_map: false,
    };
    let compiled_artifacts = celc_project::bundle::compile_project_artifacts(
        &cfg,
        false,
        &release_compile_opts,
        crate::check_linked_jit,
    )?;
    let mut release_ccms = compiled_artifacts.ccm_modules;
    if !compiled_artifacts.reachable_modules.is_empty() {
        for (k, v) in celc_project::bundle::collect_referenced_sdk_ccms(
            &compiled_artifacts.reachable_modules,
            &release_ccms,
        )? {
            release_ccms.entry(k).or_insert(v);
        }
    }

    let descriptor_path = cfg.root.join(crate::spawn::DESCRIPTOR);
    let mut entries = BTreeMap::new();
    let mut source_paths = BTreeMap::new();
    let mut raw_source_snapshots = BTreeMap::new();
    let mut actor_schemas_summary = Vec::new();
    for (name, path) in &discovered {
        let mod_entry_key = format!("modules/{name}.ccm");
        if let Ok(relative) = path.strip_prefix(&cfg.root) {
            source_paths.insert(
                relative.to_string_lossy().replace('\\', "/"),
                mod_entry_key.clone(),
            );
        }
        source_paths.insert(format!("{name}.cer"), mod_entry_key.clone());
        let src_bytes = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if let Ok(src_str) = std::str::from_utf8(&src_bytes) {
            if let Ok(prog) = celc_parser::parse_file(src_str, path) {
                for item in &prog.items {
                    if let Item::Actor(a) = item {
                        let ups: Vec<String> = a
                            .upgrades
                            .iter()
                            .map(|u| format!("{}->{}", u.from, u.to))
                            .collect();
                        actor_schemas_summary.push(serde_json::json!({
                            "module": name,
                            "actor": a.name,
                            "version": a.state_version.unwrap_or(1),
                            "fields": a.state.len(),
                            "upgrades": ups,
                        }));
                    }
                }
            }
        }
        raw_source_snapshots.insert(format!("{name}.cer"), src_bytes);
        let ccm_raw = release_ccms
            .get(name)
            .ok_or_else(|| format!("missing compiled CCM2 for {name}"))?;
        let stripped = celc_parser::ccm_codec::strip_srct_section(ccm_raw)?.into_owned();
        entries.insert(mod_entry_key, Entry { kind: 2, bytes: stripped });
    }
    if !actor_schemas_summary.is_empty() {
        entries.insert(
            "metadata/actor-schemas.bin".into(),
            Entry {
                kind: 2,
                bytes: serde_json::to_vec(&actor_schemas_summary).unwrap_or_default(),
            },
        );
    }
    if descriptor_path.is_file() {
        let metadata = crate::spawn::bounded_file(&descriptor_path, 8192)
            .map_err(|e| format!("invalid deployment descriptor: {e:?}"))?;
        for source in crate::spawn::deployment_sources(&metadata)
            .map_err(|e| format!("invalid deployment descriptor: {e:?}"))?
        {
            if entries.contains_key(&source) {
                continue;
            }
            let target_key = source_paths
                .get(&source)
                .ok_or_else(|| format!("deployment source {source} is outside the project's module set"))?;
            let bytes = entries[target_key].bytes.clone();
            entries.insert(source, Entry { kind: 2, bytes });
        }
        entries.insert(crate::spawn::DESCRIPTOR.into(), Entry { kind: 2, bytes: metadata });
    } else if opts.batch.is_some() || !actor_schemas_summary.is_empty() {
        return Err(format!(
            "Actor publication requires {} declaring the exported actors and handlers",
            descriptor_path.display()
        ));
    }

    // 3. Choose a release counter while holding the project lock.
    let counter = match opts.explicit_counter {
        Some(c) => {
            counter_store.check_counter(c)?;
            c
        }
        None => counter_store.floor(),
    };

    if opts.check_only {
        if json {
            println!(
                "{{\"ok\":true,\"command\":\"upgrade\",\"checkOnly\":true,\"app\":\"{}\",\"vsn\":\"{}\",\"nextCounter\":{},\"actorsChecked\":{}}}",
                cfg.app,
                cfg.vsn,
                counter,
                checked_actors.len()
            );
        } else {
            println!(
                "upgrade check passed for `{}` v{} (next counter={}, {} actors verified)",
                cfg.app,
                cfg.vsn,
                counter,
                checked_actors.len()
            );
        }
        return Ok(());
    }

    // 4. Sign a `cel-source-v1` Ed25519 ARB bundle and self-verify it.
    let (signing_key, pub_path) = load_or_create_signing_key(&release_dir, &opts)?;
    let manifest = format!(
        "app = \"{}\"\nvsn = \"{}\"\nentry = \"{}\"\ncounter = {}\ncompiler_abi = {}\n",
        cfg.app, cfg.vsn, cfg.entry, counter, celc_parser::ccm_codec::COMPILER_ABI
    )
    .into_bytes();
    let bundle = Bundle {
        manifest,
        target: crate::spawn::TARGET_BYTECODE_V2.to_owned(),
        abi_major: crate::spawn::ABI_BYTECODE_V2,
        entries,
    };
    let signed_bytes = sign(&bundle, &signing_key, &opts.key_id, counter)
        .map_err(|e| format!("ARB signing failed: {e:?}"))?;

    // Self-verify signature & counter floor before persisting.
    let trusted = HashMap::from([(opts.key_id.clone(), signing_key.verifying_key())]);
    let verified = verify(&signed_bytes, &trusted, counter)
        .map_err(|e| format!("ARB self-verification failed: {e:?}"))?;

    let dist_dir = cfg.root.join(&cfg.dist_dir);
    fs::create_dir_all(&dist_dir)
        .map_err(|e| format!("cannot create {}: {e}", dist_dir.display()))?;
    let arb_path = opts.output.unwrap_or_else(|| {
        dist_dir.join(format!("{}-v{}-r{}.cpr", cfg.app, cfg.vsn, counter))
    });
    // Publish the source snapshot before advancing the counter. A failed attempt
    // can retry this same revision; only the persisted floor selects a snapshot.
    let snapshot = release_dir.join("snapshots").join(counter.to_string());
    if snapshot.exists() {
        fs::remove_dir_all(&snapshot).map_err(|e| format!("clear incomplete snapshot: {e}"))?;
    }
    fs::create_dir_all(&snapshot).map_err(|e| format!("create release snapshot: {e}"))?;
    for (flat, src_bytes) in &raw_source_snapshots {
        atomic_write(&snapshot.join(flat), src_bytes)
            .map_err(|e| format!("write release snapshot {flat}: {e}"))?;
    }
    let sym_map_bytes = celc_project::bundle::format_symbol_map_json(
        &cfg.app,
        &cfg.vsn,
        &compiled_artifacts.symbol_maps,
    );
    atomic_write(&snapshot.join("symbols.map"), &sym_map_bytes)
        .map_err(|e| format!("write release snapshot symbols.map: {e}"))?;
    atomic_write(&arb_path, &signed_bytes)
        .map_err(|e| format!("cannot write {}: {e}", arb_path.display()))?;
    counter_store.advance_after_commit(counter)?;
    drop(release_lock);

    let release_id_hex: String = verified
        .release_id()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    if json {
        println!(
            "{{\"ok\":true,\"command\":\"upgrade\",\"app\":\"{}\",\"vsn\":\"{}\",\"counter\":{},\"keyId\":\"{}\",\"releaseId\":\"{release_id_hex}\",\"bytes\":{},\"bundle\":\"{}\",\"publicKey\":\"{}\",\"actorsChecked\":{}}}",
            cfg.app,
            cfg.vsn,
            counter,
            opts.key_id,
            signed_bytes.len(),
            arb_path.display().to_string().replace('\\', "\\\\"),
            pub_path.display().to_string().replace('\\', "\\\\"),
            checked_actors.len()
        );
    } else {
        println!(
            "signed upgrade `{}` v{} (counter={}, {} bytes) -> {}",
            cfg.app,
            cfg.vsn,
            counter,
            signed_bytes.len(),
            arb_path.display()
        );
        println!("  releaseId: {release_id_hex}");
        println!("  publicKey: {}", pub_path.display());
    }

    // 5. Optional batch push to running nodes via `cel publish apply`.
    if let Some(batch_conf) = &opts.batch {
        super::publish::apply_upgrade(batch_conf, arb_path, verified.release_id())?;
    }
    Ok(())
}
