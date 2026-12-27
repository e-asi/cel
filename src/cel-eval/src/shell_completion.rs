//! Candidate strings replace the identifier immediately before the cursor.
use super::{empty_program, Session};
use celc_parser::{call_lowering::base_name, Item};
use celc_project::code_path;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const COMMANDS: &[&str] = &[
    "abort()",
    "apply(",
    "bindings()",
    "cd(",
    "clone(",
    "definitions()",
    "drop(",
    "eval(",
    "h()",
    "help()",
    "len(",
    "l(",
    "load(",
    "ls()",
    "memory()",
    "map_new()",
    "modules()",
    "node()",
    "nodes()",
    "print(",
    "pwd()",
    "q()",
    "quit()",
    "reload()",
    "reset()",
    "setcookie(",
    "vec_new()",
    "vec_push(",
];
const LEGACY: &[&str] = &[
    ":abort",
    ":begin",
    ":bindings",
    ":definitions",
    ":drop ",
    ":dump",
    ":end",
    ":eval ",
    ":exports ",
    ":help",
    ":load ",
    ":modules",
    ":purge ",
    ":quit",
    ":reload",
    ":reset",
];

fn runtime_functions() -> &'static BTreeMap<String, BTreeSet<String>> {
    static INDEX: OnceLock<BTreeMap<String, BTreeSet<String>>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index = BTreeMap::<_, BTreeSet<_>>::new();
        let mut add = |name: &str| {
            if let Some((owner, member)) = name.rsplit_once("::") {
                index
                    .entry(owner.replace("::", "."))
                    .or_default()
                    .insert(member.to_owned());
            }
        };
        for name in celc_parser::value_builtins::NAMES {
            add(name);
        }
        add("std::debug::stacktrace");
        let builtins = celc_async_mir::builtins::inject(&empty_program())
            .expect("empty program accepts compiler builtin signatures");
        for item in &builtins.items {
            if let Item::Function(function) = item {
                add(&function.name);
            }
        }
        index
    })
}

// These short forms are recognized only by the parser's single-colon syntax.
fn collection_members(namespace: &str) -> &'static [&'static str] {
    match namespace {
        "vec" => &[
            "new", "from", "with_capacity", "push", "pop", "insert", "remove",
            "clear", "reverse", "extend", "truncate", "swap", "reserve",
            "capacity", "is_empty", "clone", "len",
        ],
        "maps" => &["new", "get", "put", "has", "remove", "clear", "is_empty", "len"],
        "string" => &[
            "len",
            "eq",
            "concat",
            "slice",
            "clone",
            "push",
            "insert",
            "remove_range",
            "replace_range",
            "truncate",
            "clear",
            "contains",
            "starts_with",
            "ends_with",
            "find",
            "is_empty",
        ],
        "binary" => &["new", "push", "extend", "clear", "len"],
        _ => &[],
    }
}

fn command_argument(before: &str) -> Option<&str> {
    let text = before.trim();
    let command = text
        .strip_suffix('"')?
        .trim_end()
        .strip_suffix('(')?
        .trim_end();
    Some(command.strip_prefix("user_default::").unwrap_or(command))
}

pub(crate) fn completion_start(input: &str) -> usize {
    input
        .trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | ':' | '.'))
        .len()
}

impl Session {
    pub fn completion_candidates(&self, input: &str) -> Vec<String> {
        let (before, token) = input.split_at(completion_start(input));
        let argument = command_argument(before);
        let legacy = before.trim();
        let mut names = BTreeSet::new();
        let mut add = |s: &str| {
            if s.starts_with(token) {
                names.insert(s.to_owned());
            }
        };
        if argument == Some("drop") || legacy == ":drop" {
            for binding in &self.bindings {
                add(&binding.parameter.name);
            }
        } else if argument == Some("load") || matches!(legacy, ":load" | ":exports" | ":purge") {
            self.complete_modules(token, true, &mut add);
        } else if before.ends_with('?') {
            for label in self
                .macros
                .names()
                .filter_map(|label| label.strip_prefix("macro "))
            {
                add(label.split('/').next().unwrap_or(label));
            }
        } else if token.starts_with(':') {
            for command in LEGACY {
                add(command);
            }
        } else if let Some(index) = token.rfind([':', '.']) {
            let separator = if token[..=index].ends_with("::") {
                "::"
            } else if token.as_bytes()[index] == b':' {
                ":"
            } else {
                "."
            };
            let owner = &token[..index + 1 - separator.len()];
            if separator != ":" {
                self.complete_modules(token, false, &mut add);
            }
            if !owner.is_empty() && !(separator == ":" && owner.contains([':', '.'])) {
                let module = owner.replace("::", ".");
                let mut add_member = |name: &str| add(&format!("{owner}{separator}{name}"));
                if separator == ":" {
                    for member in collection_members(owner) {
                        add_member(member);
                    }
                }
                if separator == "::" || (separator == "." && code_path::bundled(&module)) {
                    if let Some(members) = runtime_functions().get(&module) {
                        for member in members {
                            add_member(member);
                        }
                    }
                }
                for member in self.completion_exports(&module) {
                    add_member(&member);
                }
            }
        } else {
            for command in COMMANDS {
                add(command);
            }
            for namespace in ["vec", "maps", "str", "binary"] {
                add(namespace);
            }
            for binding in &self.bindings {
                add(&binding.parameter.name);
            }
            for key in self.definitions.keys() {
                if let Some((kind, name)) = key.split_once(' ') {
                    if kind != "impl"
                        && !name.starts_with("__cel_")
                        && !celc_parser::is_default_helper_name(name)
                    {
                        add(base_name(name));
                    }
                }
            }
            if let Some(snapshot) = &self.modules {
                for name in snapshot.unqualified_functions() {
                    add(name);
                }
            }
            self.complete_modules(token, false, &mut add);
        }
        names.into_iter().collect()
    }

    fn complete_modules(&self, token: &str, load: bool, mut add: impl FnMut(&str)) {
        let qualified = !load && token.contains("::");
        let prefix = if qualified {
            token.replace("::", ".")
        } else {
            token.to_owned()
        };
        let mut module = |name: &str| {
            if name.starts_with(&prefix) {
                if qualified {
                    add(&name.replace('.', "::"));
                } else {
                    add(name);
                }
            }
        };
        for &name in celc_project::standard_module_names() {
            module(name);
            if prefix.starts_with("std") {
                for alias in code_path::aliases(code_path::canonical(name)) {
                    module(alias);
                }
            }
        }
        for name in self.modules() {
            module(code_path::source_name(name));
        }
        if qualified {
            for name in runtime_functions().keys() {
                module(name);
            }
        }
        if let Ok(dirs) = self
            .config
            .code_path
            .directories(Some(&self.config.module_root))
        {
            for name in code_path::module_candidates(&dirs, &prefix) {
                module(&name);
            }
        }
    }

    fn completion_exports(&self, module: &str) -> Vec<String> {
        let Ok(dirs) = self.config.code_path.directories(Some(&self.config.module_root)) else {
            return Vec::new();
        };
        let Ok(key) = code_path::resolve(module, &dirs, false) else {
            return Vec::new();
        };
        if let Some(snapshot) = &self.modules {
            if snapshot.modules().contains(&key) {
                return snapshot
                    .exported_functions(key)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
            }
        }
        if code_path::is_bundled_key(key) {
            return celc_project::standard_module_exports(key);
        }
        celc_project::shell::module_exports(&dirs, module, crate::MAX_SOURCE_BYTES as u64)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Config;
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn session(root: PathBuf) -> Session {
        Session::new(Config {
            module_root: root,
            check_only: true,
            schedulers: 1,
            ..Config::default()
        })
        .unwrap()
    }

    #[test]
    fn standard_namespaces_and_callable_members() {
        let mut session = session(".".into());
        let candidates = |text: &str| session.completion_candidates(text);
        assert!(candidates("std::et").contains(&"std::ets".into()));
        assert!(candidates("call(\n  std::ets::new_s").contains(&"std::ets::new_set".into()));
        assert!(candidates("std::en").contains(&"std::env".into()));
        assert_eq!(candidates("std::env::ar"), ["std::env::args"]);
        assert!(candidates("std::net::tcp_nod").contains(&"std::net::tcp_nodelay".into()));
        assert!(candidates("std.ets.new_s").contains(&"std.ets.new_set".into()));
        assert_eq!(candidates("lists:reve"), ["lists:reverse"]);
        assert_eq!(candidates("maps:h"), ["maps:has"]);
        assert!(candidates("maps:conta").is_empty());
        assert_eq!(
            candidates("vec:"),
            [
                "vec:all", "vec:any", "vec:capacity", "vec:clear", "vec:clone", "vec:concat",
                "vec:contains", "vec:dedup", "vec:dedup_hash", "vec:drop", "vec:enumerate", "vec:extend",
                "vec:filter", "vec:find", "vec:first", "vec:flatten", "vec:fold",
                "vec:from", "vec:get", "vec:index_of", "vec:insert", "vec:is_empty",
                "vec:last", "vec:len", "vec:map", "vec:new", "vec:pop", "vec:push",
                "vec:remove", "vec:repeat", "vec:reserve", "vec:reverse", "vec:slice", "vec:swap", "vec:take",
                "vec:truncate", "vec:with_capacity", "vec:zip",
            ]
        );
        assert!(candidates("load(\"std.ma").contains(&"std.math".into()));
        assert!(candidates("load(\"ma").contains(&"math".into()));
        assert_eq!(candidates("math:cla"), ["math:clamp"]);
        assert_eq!(candidates("load(\"utT"), ["utTc"]);
        assert!(candidates("load(\"std.net").is_empty());
        assert!(candidates("load(\"std.ets.new").is_empty());
        assert!(session.module_imports().is_empty());
        session.submit("std::math::abs_f64(-1.0).").unwrap();
        session.submit("std.math.abs_f64(-1.0).").unwrap();
    }

    struct Project(PathBuf);

    #[test]
    fn ets_candidates_execute_in_the_owning_shell_service() {
        use celc_mir::sum_layout::Value;
        let mut owner = Session::new(Config {
            schedulers: 1,
            ..Config::default()
        })
        .unwrap();
        let mut other = Session::new(Config {
            schedulers: 1,
            ..Config::default()
        })
        .unwrap();
        let new = owner.completion_candidates("std.ets.new_s");
        assert_eq!(new, ["std.ets.new_set"]);
        let created = owner
            .submit(&format!("{}(\"u64,u64\", 0).", new[0]))
            .unwrap();
        let Some(Value::Ok(handle)) = created.outcome.reply else {
            panic!("could not create table: {:?}", created.outcome)
        };
        let Value::U64(handle) = *handle else {
            panic!("invalid table handle")
        };
        let register = format!("std::ets::register_name({handle}, \"completion_table\").");
        let lookup = "std::ets::whereis(\"completion_table\").";
        assert_eq!(
            owner.submit(&register).unwrap().outcome.reply,
            Some(Value::Ok(Box::new(Value::Bool(true))))
        );
        assert_eq!(
            owner.submit(lookup).unwrap().outcome.reply,
            Some(Value::Ok(Box::new(Value::Some(Box::new(Value::U64(
                handle
            ))))))
        );
        let missing = Some(Value::Ok(Box::new(Value::None)));
        assert_eq!(other.submit(lookup).unwrap().outcome.reply, missing);
        let len = format!("std::ets::len({handle}).");
        assert!(matches!(
            other.submit(&len).unwrap().outcome.reply,
            Some(Value::Err(_))
        ));
        owner.reset();
        assert_eq!(owner.submit(lookup).unwrap().outcome.reply, missing);
        assert!(matches!(
            owner.submit(&len).unwrap().outcome.reply,
            Some(Value::Err(_))
        ));
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn project_and_snapshot_exports_follow_the_code_path_and_visibility() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Project(
            std::env::temp_dir().join(format!("cel-completion-{}-{stamp}", std::process::id())),
        );
        let lib = root.0.join("lib");
        fs::create_dir_all(lib.join("app")).unwrap();
        let file = lib.join("app").join("math.cer");
        fs::write(
            lib.join("common.cer"),
            "module common. export [?TWO]. -define(TWO, 2).",
        )
        .unwrap();
        fs::write(&file, "module app.math. export [twice/1, twice/2]. twice(n:i64):i64 -> n * ?common::TWO. twice(n:i64,m:i64):i64 -> n+m. hidden():i64 -> 0.").unwrap();
        let mut session = session(root.0.clone());
        session.config.code_path.prepend.push(lib);
        assert!(session
            .completion_candidates("load(\"app.ma")
            .contains(&"app.math".into()));
        assert_eq!(
            session.completion_candidates("app::math::"),
            ["app::math::twice"]
        );
        assert_eq!(
            session.completion_candidates("app.math.hid"),
            Vec::<String>::new()
        );
        assert!(session.completion_candidates("twic").is_empty());
        session.submit("app.math.twice(21).").unwrap();
        fs::write(&file, "invalid replacement").unwrap();
        assert_eq!(
            session.completion_candidates("app.math.twi"),
            ["app.math.twice"]
        );
        assert_eq!(session.completion_candidates("twic"), ["twice"]);
        session.submit("answer:i64 = twice(21).").unwrap();
        assert_eq!(session.completion_candidates("let x = answ"), ["answer"]);
        assert_eq!(session.completion_candidates("drop(\"answ"), ["answer"]);
        session.submit("累计:i64 = 2.").unwrap();
        assert_eq!(session.completion_candidates("1 + 累"), ["累计"]);
    }

    #[test]
    fn shell_allows_file_io_by_default_and_respects_no_io() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = Project(std::env::temp_dir().join(format!("ucell_shell_io_{}_{}", std::process::id(), stamp)));
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.0.join("hello.txt"), "ok-io").unwrap();

        let io_cfg = cel_nested_vm::std_io::Config {
            root: dir.0.clone(),
            ..Default::default()
        };
        let mut enabled = Session::new(Config {
            schedulers: 1,
            io: Some(io_cfg),
            ..Config::default()
        })
        .unwrap();
        let out = match enabled.submit("await std::fs::read_text(\"hello.txt\", 1024).") {
            Ok(out) => out,
            Err(errs) => panic!("shell should allow file I/O by default: {errs:?}"),
        };
        let rendered = format!("{:?}", out.outcome);
        assert!(
            rendered.contains("ok-io"),
            "expected file content in shell result, got: {rendered}"
        );

        let mut disabled = Session::new(Config {
            schedulers: 1,
            io: None,
            ..Config::default()
        })
        .unwrap();
        let errs = match disabled.submit("await std::fs::read_text(\"hello.txt\", 1024).") {
            Ok(_) => panic!("shell with io: None should reject file I/O"),
            Err(errs) => errs,
        };
        assert!(
            errs.iter().any(|d| d.code == "E_IO_DISABLED"),
            "expected E_IO_DISABLED, got: {errs:?}"
        );
    }
}
