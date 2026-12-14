//! An independent, synchronous Cel session for one authenticated Observer connection.
use crate::shell::{Config, Session};
use serde_json::{json, Value};
use std::time::Duration;

pub(super) const SOURCE_BYTES: usize = 2048;
const SESSION_SOURCE_BYTES: usize = 32 * 1024;
const DISPLAY_BYTES: usize = 8 * 1024;
const MEMORY_BYTES: usize = 2 * 1024 * 1024;
// The VM reports fuel after a submission. Deadlines bound work within each submission.
const SESSION_FUEL: u64 = 8_000_000;

#[derive(Default)]
pub(super) struct WebShell {
    session: Option<Session>,
    source_bytes: usize,
    fuel: u64,
}

impl WebShell {
    pub(super) fn submit(&mut self, source: &str) -> Value {
        match self.evaluate(source) {
            Ok(output) => json!({"view":"shell","ok":true,"output":output}),
            Err(mut output) => {
                if output.len() > DISPLAY_BYTES {
                    let mut end = DISPLAY_BYTES - 3;
                    while !output.is_char_boundary(end) { end -= 1; }
                    output.truncate(end);
                    output.push('…');
                }
                json!({"view":"shell","ok":false,"output":output})
            }
        }
    }

    fn evaluate(&mut self, source: &str) -> Result<String, String> {
        if source.trim().is_empty() || source.len() > SOURCE_BYTES {
            return Err("Enter 1–2048 bytes of Cel source.".into());
        }
        if self.source_bytes.saturating_add(source.len()) > SESSION_SOURCE_BYTES || self.fuel >= SESSION_FUEL {
            return Err("Session budget reached. Reset the shell to continue.".into());
        }
        self.source_bytes += source.len();
        if self.session.is_none() {
            let config = Config {
                io: None, allow_node: false, schedulers: 1, max_actors: 0,
                request_timeout: Duration::from_millis(250),
                options: crate::Options {
                    max_depth: 64, max_memory_bytes: MEMORY_BYTES, max_output_bytes: DISPLAY_BYTES,
                    ..Default::default()
                },
                ..Default::default()
            };
            self.session = Some(Session::pure_observer(config).map_err(diagnostic)?);
        }
        let session = self.session.as_mut().expect("session initialized");
        let (execution, raw) = session.submit_with_shape(source.trim()).map_err(diagnostic)?;
        let outcome = execution.outcome;
        // Cap a single failed/timed-out submission to 1/4 of SESSION_FUEL so one
        // runaway loop hitting the 250ms deadline in release JIT does not lock the
        // entire debug shell immediately; 4 consecutive runaway loops still trip the cap.
        let fuel_charge = if outcome.error.is_some() {
            outcome.stats.fuel_used.min(SESSION_FUEL / 4)
        } else {
            outcome.stats.fuel_used
        };
        self.fuel = self.fuel.saturating_add(fuel_charge);
        if let Some(error) = outcome.error { return Err(format!("{}: {error}", error.code())); }
        let mut output = String::from_utf8_lossy(&outcome.output).into_owned();
        if output.len() > DISPLAY_BYTES { return Ok("[output exceeds the display limit]".into()); }
        if let (Some(shape), Some(raw_shape), Some(reply)) = (execution.result_type, raw, outcome.reply) {
            if !output.is_empty() && !output.ends_with('\n') && output.len() < DISPLAY_BYTES { output.push('\n'); }
            let remaining = DISPLAY_BYTES.saturating_sub(output.len());
            match crate::cli::shell_value_text(&shape, &raw_shape, &reply, remaining) {
                Ok(result) => output.push_str(&result),
                Err(()) => return Ok("[result exceeds the display limit]".into()),
            }
        }
        if output.is_empty() { output.push_str("ok"); }
        Ok(output)
    }
}

fn diagnostic(errors: Vec<crate::Diagnostic>) -> String {
    errors.first().map(|e| format!("{}: {}", e.code, e.message))
        .unwrap_or_else(|| "Invalid Cel input.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit(shell: &mut WebShell, source: &str) -> String {
        let reply = shell.submit(source);
        assert_eq!(reply["ok"], true, "{source}: {reply}");
        reply["output"].as_str().unwrap().into()
    }

    #[test]
    fn definitions_and_closures_are_private_and_persistent() {
        let mut shell = WebShell::default();
        assert_eq!(submit(&mut shell, "double(x: i64): i64 -> x * 2."), "ok");
        assert_eq!(submit(&mut shell, "f: Fn<i64,i64> = fn (x: i64): i64 -> x + 1 end."), "ok");
        assert_eq!(submit(&mut shell, "double(f(20))."), "42");
        assert_eq!(submit(&mut shell, "(fn (n: i64): i64 -> n * 2 end)(21)."), "42");
        assert_eq!(WebShell::default().submit("double(f(20)).")["ok"], false);
        assert_eq!(submit(&mut shell, "lists:map(f, lists:seq(1, 3))."), "[2, 3, 4]");
        assert_eq!(submit(&mut shell, "string:trim(\" words \")."), "\"words\"");
    }

    #[test]
    fn service_effects_are_rejected_before_installing_definitions() {
        let mut shell = WebShell::default();
        for source in ["observer:stop().", "code:eval(\"1+1\").", "os:getenv(\"PATH\").",
            "bad(): bool -> std::process::shutdown_requested().",
            "actor Worker { state {} }", "unknown_project_module:run().", "-include(\"test.cer\").",
            "-define(VALUE, 21)."] {
            assert_eq!(shell.submit(source)["ok"], false, "{source}");
        }
        assert_eq!(shell.submit("bad().")["ok"], false);
        assert_eq!(submit(&mut shell, "base = 8, include = 2, base - include."), "6");
        assert_eq!(submit(&mut shell, "base-include."), "6");
        assert_eq!(submit(&mut shell, "3*4."), "12");
    }

    #[test]
    fn standard_modules_work_without_any_resolvable_source_directory() {
        let missing = std::path::PathBuf::from("cel-observer-shell-no-project-required.invalid");
        assert!(!missing.exists());
        let config = Config { module_root: missing.clone(), io: None, ..Default::default() };
        let session = Session::pure_observer(config).unwrap();
        let mut shell = WebShell { session: Some(session), ..Default::default() };
        assert_eq!(submit(&mut shell, "lists:sum(lists:seq(1, 5))."), "15");
        assert!(!missing.exists());
    }

    #[test]
    fn submissions_and_retained_work_are_bounded() {
        let mut shell = WebShell::default();
        assert_eq!(shell.submit(&"x".repeat(SOURCE_BYTES + 1))["ok"], false);
        assert_eq!(shell.submit("xs = lists:seq(1, 1000000).")["ok"], false);
        assert_eq!(shell.submit("xs.")["ok"], false);
        assert_eq!(shell.submit("while true { }")["ok"], false);
        let report = shell.submit("string:repeat(\"x\", 9000).");
        assert!(report["output"].as_str().unwrap().len() <= DISPLAY_BYTES);
        assert_eq!(submit(&mut shell, "4 * 5."), "20");
        shell.source_bytes = SESSION_SOURCE_BYTES;
        assert_eq!(shell.submit("1.")["ok"], false);
        let mut fresh = WebShell { fuel: SESSION_FUEL, ..Default::default() };
        assert_eq!(fresh.submit("1.")["ok"], false);
    }
}
