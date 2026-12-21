//! Lossless source whitespace formatter: preserve literal spellings, comments,
//! token adjacency and line count (including ?LINE).
use std::io::{self, Read, Write};
use celc_lexer::MAX_SOURCE_BYTES;

const USAGE: &str = "cel fmt FILE.cer|- [--style erlang|rust] [--pretty] [--max-width N] [--check] [--write]\n\
Print formatted source to stdout; --check returns 1 when formatting differs; --write updates FILE in place.\n\
Default normalizes whitespace without moving source lines; --pretty re-indents blocks and wraps long lines.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    Erlang,
    Rust,
}

impl Style {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s {
            "erlang" => Ok(Self::Erlang),
            "rust" => Ok(Self::Rust),
            other => Err(format!("unknown style `{other}` (expected `erlang` or `rust`)")),
        }
    }
}

pub(crate) fn format_source_with_style(source: &str, style: Style) -> Result<String, String> {
    let base = celc_parser::formatter::format_source(source).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| format!("{}..{}: {}", e.span.start, e.span.end, e.message))
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    match style {
        Style::Erlang | Style::Rust => Ok(base),
    }
}

fn read_source(input: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    input
        .take((MAX_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err("formatter source byte budget exceeded".into());
    }
    String::from_utf8(bytes).map_err(|_| "source must be UTF-8".into())
}

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let mut file: Option<&str> = None;
    let mut check = false;
    let mut write_in_place = false;
    let mut pretty = false;
    let mut max_width: usize = 100;
    let mut style = Style::Erlang;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--check" => {
                check = true;
                i += 1;
            }
            "--write" | "-w" => {
                write_in_place = true;
                i += 1;
            }
            "--pretty" => {
                pretty = true;
                i += 1;
            }
            "--max-width" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--max-width requires a positive integer\n{USAGE}");
                    return 2;
                };
                match val.parse::<usize>() {
                    Ok(n) if n >= 40 => max_width = n,
                    _ => {
                        eprintln!("invalid --max-width `{val}` (expected integer >= 40)\n{USAGE}");
                        return 2;
                    }
                }
                i += 2;
            }
            "--style" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--style requires `erlang` or `rust`\n{USAGE}");
                    return 2;
                };
                match Style::parse(val) {
                    Ok(s) => style = s,
                    Err(err) => {
                        eprintln!("{err}\n{USAGE}");
                        return 2;
                    }
                }
                i += 2;
            }
            flag if flag.starts_with("--style=") => {
                let val = &flag["--style=".len()..];
                match Style::parse(val) {
                    Ok(s) => style = s,
                    Err(err) => {
                        eprintln!("{err}\n{USAGE}");
                        return 2;
                    }
                }
                i += 1;
            }
            flag if flag.starts_with('-') && flag != "-" => {
                eprintln!("unknown option: {flag}\n{USAGE}");
                return 2;
            }
            positional => {
                if file.replace(positional).is_some() {
                    eprintln!("unexpected extra argument: {positional}\n{USAGE}");
                    return 2;
                }
                i += 1;
            }
        }
    }
    let Some(file) = file else {
        eprintln!("{USAGE}");
        return 2;
    };
    if write_in_place && file == "-" {
        eprintln!("--write cannot be used with stdin `-`");
        return 2;
    }
    let source = if file == "-" {
        read_source(io::stdin().lock())
    } else {
        std::fs::File::open(file)
            .map_err(|e| e.to_string())
            .and_then(read_source)
    };
    let result = source.and_then(|source| {
        let formatted = if pretty {
            celc_parser::formatter::format_source_pretty(&source, max_width).map_err(|errors| {
                errors
                    .into_iter()
                    .map(|e| format!("{}..{}: {}", e.span.start, e.span.end, e.message))
                    .collect::<Vec<_>>()
                    .join("\n")
            })?
        } else {
            format_source_with_style(&source, style)?
        };
        Ok((source, formatted))
    });
    match result {
        Ok((source, formatted)) if check => {
            if source == formatted {
                0
            } else {
                eprintln!("{file}: formatting differs");
                1
            }
        }
        Ok((source, formatted)) if write_in_place => {
            if source == formatted {
                return 0;
            }
            match std::fs::write(file, formatted.as_bytes()) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("{file}: {err}");
                    1
                }
            }
        }
        Ok((_, formatted)) => {
            if io::stdout().lock().write_all(formatted.as_bytes()).is_ok() {
                0
            } else {
                1
            }
        }
        Err(error) => {
            eprintln!("{file}: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celc_lexer::{tokenize, Kind};

    #[test]
    fn normalizes_only_existing_whitespace_and_is_idempotent() {
        let source = "f(x: i64): i64 ->  \r\n\t  x  +  1.  \r\n";
        let formatted = format_source_with_style(source, Style::Erlang).unwrap();
        assert_eq!(formatted, "f(x: i64): i64 ->\r\n      x + 1.\r\n");
        assert_eq!(format_source_with_style(&formatted, Style::Erlang).unwrap(), formatted);
        assert_eq!(format_source_with_style(&formatted, Style::Rust).unwrap(), formatted);
    }

    #[test]
    fn preserves_literal_spelling_comments_and_token_adjacency() {
        let source = r#"f(): String ->  // keep   me
    x = r"  raw  ",
    y = """ a
  b  """,
    "${format(/* } */ " x ")}",
    mod:call(x, y)."#;
        let formatted = format_source_with_style(source, Style::Erlang).unwrap();
        let a = tokenize(source).unwrap();
        let b = tokenize(&formatted).unwrap();
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.kind, y.kind);
            assert_eq!(&source[x.span.clone()], &formatted[y.span.clone()]);
        }
        for (x, y) in a.windows(2).zip(b.windows(2)) {
            if !matches!(x[1].kind, Kind::Eof) {
                assert_eq!(x[0].span.end == x[1].span.start, y[0].span.end == y[1].span.start);
            }
        }
        assert_eq!(source.lines().count(), formatted.lines().count());
        assert!(formatted.contains("// keep   me"));
    }
}
