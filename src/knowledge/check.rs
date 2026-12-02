//! Static checks of Sonic Pi code against the installed catalog: names that would fail at run
//! time. Best-effort: only literal symbols are checked (`use_synth :x`, not `use_synth var`).

use serde::Serialize;

use super::{Catalog, suggest};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub line: usize,
    /// `unknown_synth`, `unknown_effect`, `unknown_sample`, `unknown_scale`, `unknown_chord`,
    /// or `reserved_variable_name`.
    pub kind: &'static str,
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
}

/// Blank out string literals and comments (keeping line breaks and positions), like Sonic Pi's
/// preparser does before its own checks.
pub fn mask(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' => {
                out.push(' ');
                while let Some(&n) = chars.peek() {
                    if n == '\n' {
                        break;
                    }
                    out.push(' ');
                    chars.next();
                }
            }
            '"' | '\'' => {
                out.push(' ');
                let mut escaped = false;
                for n in chars.by_ref() {
                    out.push(if n == '\n' { '\n' } else { ' ' });
                    if escaped {
                        escaped = false;
                    } else if n == '\\' {
                        escaped = true;
                    } else if n == c {
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Byte offsets where `word` occurs as a whole identifier in `line`.
fn ident_positions<'a>(line: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    line.match_indices(word).map(|(i, _)| i).filter(move |&i| {
        let before = line[..i].chars().next_back();
        let after = line[i + word.len()..].chars().next();
        before.is_none_or(|c| !is_ident(c) && c != ':' && c != '.')
            && after.is_none_or(|c| !is_ident(c) && c != '?' && c != '!' && c != ':')
    })
}

/// The symbol literal starting `rest` (after optional spaces / `(`), e.g. ` :tb303, x` -> tb303.
fn leading_symbol(rest: &str) -> Option<&str> {
    let rest = rest.trim_start().trim_start_matches('(').trim_start();
    let sym = rest.strip_prefix(':')?;
    let end = sym.find(|c: char| !is_ident(c)).unwrap_or(sym.len());
    (end > 0).then(|| &sym[..end])
}

/// The symbol that is the *second* argument, e.g. `scale(:c, :minor)` -> minor.
fn second_symbol(rest: &str) -> Option<&str> {
    let rest = rest.trim_start().trim_start_matches('(');
    let mut depth = 0i32;
    for (i, c) in rest.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            ',' if depth == 0 => return leading_symbol(&rest[i + 1..]),
            _ => {}
        }
    }
    None
}

/// At most this many findings are reported (the first ones, in line order): enough to act on, and it
/// keeps responses and suggestion work bounded for very large programs.
pub const MAX_FINDINGS: usize = 50;

pub fn check(code: &str, cat: &Catalog) -> Vec<Finding> {
    let masked = mask(code);
    let mut out = Vec::new();
    let synths: Vec<&str> = cat.synths.iter().map(|s| s.name.as_str()).collect();
    let fx: Vec<&str> = cat.fx.iter().map(|s| s.name.as_str()).collect();
    // `use_external_synths true` allows synths/FX from custom SynthDefs loaded with
    // `load_synthdefs` (runtime-verified), so their names can't be checked against the catalog.
    let external = masked
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .collect::<Vec<_>>()
        .windows(3)
        .any(|w| {
            matches!(w[0], "use_external_synths" | "with_external_synths")
                && w.iter().skip(1).any(|t| *t == "true")
        });

    for (i, line) in masked.lines().enumerate() {
        if out.len() >= MAX_FINDINGS {
            break;
        }
        let n = i + 1;
        let mut push = |kind, name: &str, what: &str, known: &[&str]| {
            out.push(Finding {
                line: n,
                kind,
                name: name.to_string(),
                message: format!("line {n}: `:{name}` is not a {what} in this Sonic Pi version"),
                suggestions: suggest(name, known.iter().copied()),
            });
        };

        for f in ["use_synth", "with_synth", "synth"] {
            for p in ident_positions(line, f) {
                if let Some(s) = leading_symbol(&line[p + f.len()..]) {
                    if !external && !synths.contains(&s) {
                        push("unknown_synth", s, "synth", &synths);
                    }
                }
            }
        }
        for p in ident_positions(line, "with_fx") {
            if let Some(s) = leading_symbol(&line[p + "with_fx".len()..]) {
                if !external && !fx.contains(&s) {
                    push("unknown_effect", s, "effect (FX)", &fx);
                }
            }
        }
        for p in ident_positions(line, "sample") {
            if let Some(s) = leading_symbol(&line[p + "sample".len()..]) {
                if !cat.has_sample(s) {
                    let all: Vec<&str> = cat.all_sample_names().collect();
                    push("unknown_sample", s, "built-in sample", &all);
                }
            }
        }
        for (f, table, what) in [
            ("scale", &cat.scales, "scale"),
            ("chord", &cat.chords, "chord"),
        ] {
            for p in ident_positions(line, f) {
                if let Some(s) = second_symbol(&line[p + f.len()..]) {
                    if !table.contains_key(s) {
                        let known: Vec<&str> = table.keys().map(String::as_str).collect();
                        push(
                            if f == "scale" {
                                "unknown_scale"
                            } else {
                                "unknown_chord"
                            },
                            s,
                            what,
                            &known,
                        );
                    }
                }
            }
        }

        // Sonic Pi's PreParser rejects built-in "vector" fn names used as variables.
        for f in &cat.vec_fns {
            for p in ident_positions(line, f) {
                let after = line[p + f.len()..].trim_start();
                let Some(rest) = after.strip_prefix('=') else {
                    continue;
                };
                if rest.starts_with(|c: char| c.is_whitespace() || is_ident(c)) {
                    out.push(Finding {
                        line: n,
                        kind: "reserved_variable_name",
                        name: f.clone(),
                        message: format!(
                            "line {n}: `{f}` is a built-in function and Sonic Pi refuses to run code that uses it as a variable name; rename the variable"
                        ),
                        suggestions: vec![format!("my_{f}")],
                    });
                }
            }
        }
    }
    out.truncate(MAX_FINDINGS);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::fixture;

    #[test]
    fn findings_are_capped() {
        let code = "sample :zz\n".repeat(20_000);
        let t = std::time::Instant::now();
        assert_eq!(check(&code, &fixture()).len(), MAX_FINDINGS);
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
    }

    fn kinds(code: &str) -> Vec<(&'static str, String)> {
        check(code, &fixture())
            .into_iter()
            .map(|f| (f.kind, f.name))
            .collect()
    }

    #[test]
    fn valid_music_code_has_no_findings() {
        let code = "use_synth :tb303\nlive_loop :a do\n  with_fx :reverb, room: 0.8 do\n    play scale(:e3, :minor_pentatonic).choose\n    play chord(:a3, :m7), release: 2\n    synth :prophet, note: 50\n  end\n  sample :loop_amen, beat_stretch: 4\n  sleep 1\nend\nnotes = scale(:c, :major)\nif scale == 1 then end\n";
        assert_eq!(kinds(code), vec![]);
    }

    #[test]
    fn flags_unknown_names_with_suggestions() {
        let f = check(
            "use_synth :tb_303\nwith_fx :reverbb do\nend\nsample :loop_amenn\nplay scale(:c, :mjor)\nplay chord(:c, :m77)",
            &fixture(),
        );
        let k: Vec<&str> = f.iter().map(|x| x.kind).collect();
        assert_eq!(
            k,
            [
                "unknown_synth",
                "unknown_effect",
                "unknown_sample",
                "unknown_scale",
                "unknown_chord"
            ]
        );
        assert!(f[0].suggestions.contains(&"tb303".to_string()));
        assert!(f[1].suggestions.contains(&"reverb".to_string()));
        assert_eq!(f[3].line, 5);
    }

    #[test]
    fn flags_reserved_variable_names_like_the_preparser() {
        assert_eq!(
            kinds("scale = scale(:c, :major)"),
            vec![("reserved_variable_name", "scale".to_string())]
        );
        assert_eq!(
            kinds("chord=1"),
            vec![("reserved_variable_name", "chord".to_string())]
        );
        assert_eq!(kinds("x = 1 if scale == 2"), vec![]);
    }

    #[test]
    fn external_synths_are_allowed_when_enabled() {
        let code = "load_synthdefs \"/x\"\nuse_external_synths true\nsynth :ms_sine_bell, note: 60\nwith_fx :my_fx do\nend";
        assert_eq!(kinds(code), vec![]);
        assert_eq!(
            kinds("synth :ms_sine_bell"),
            vec![("unknown_synth", "ms_sine_bell".to_string())]
        );
        assert_eq!(
            kinds("use_external_synths false\nsynth :ms_sine_bell").len(),
            1
        );
    }

    #[test]
    fn strings_and_comments_are_ignored() {
        assert_eq!(
            kinds("# use_synth :nope\nputs \"sample :nope\"\nputs 'with_fx :nope'"),
            vec![]
        );
        assert_eq!(mask("a # c\nb"), "a    \nb");
    }

    proptest::proptest! {
        #[test]
        fn never_panics(s in "\\PC*") {
            let _ = check(&s, &fixture());
        }
    }
}
