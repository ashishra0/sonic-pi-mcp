//! Pre-flight checks for Sonic Pi code.
//!
//! IMPORTANT: the policy check is a *guard rail* against obvious host access by an agent, not
//! a sandbox. Sonic Pi code is arbitrary Ruby; determined code can evade any string filter.
//! The real boundary is the MCP client's per-call approval. See docs/SECURITY.md.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::error::{Error, ErrorCode, Result};

/// Reject inputs that cannot be sent or wrapped correctly.
pub fn check_input(code: &str, max_bytes: usize) -> Result<()> {
    let invalid = |m: String| Err(Error::new(ErrorCode::InvalidInput, m));
    if code.trim().is_empty() {
        return invalid("code is empty".into());
    }
    if code.len() > max_bytes {
        return invalid(format!(
            "code is {} bytes; the limit is {max_bytes}",
            code.len()
        ));
    }
    if code.contains('\0') {
        return invalid("code contains a NUL byte, which OSC strings cannot carry".into());
    }
    if code.lines().any(|l| l.trim_end() == "__END__") {
        return invalid(
            "`__END__` is not supported: it would cut off the acknowledgement wrapper".into(),
        );
    }
    Ok(())
}

/// Identifiers/fragments giving access to the host beyond making music.
const BLOCKED: &[(&str, &str)] = &[
    ("system", "runs shell commands"),
    ("exec", "replaces the process / runs commands"),
    ("spawn", "runs commands"),
    ("fork", "creates processes"),
    ("syscall", "raw system calls"),
    ("`", "backticks run shell commands"),
    ("%x", "runs shell commands"),
    ("IO", "raw file/process IO"),
    ("File", "filesystem access"),
    ("Dir", "filesystem access"),
    ("FileUtils", "filesystem access"),
    ("Pathname", "filesystem access"),
    ("Kernel", "unrestricted core methods"),
    ("Process", "process control"),
    ("Open3", "runs commands"),
    ("Socket", "network access"),
    ("TCPSocket", "network access"),
    ("UDPSocket", "network access"),
    ("Net", "network access"),
    ("URI", "network access"),
    ("open", "files, pipes and URLs"),
    ("require", "loads arbitrary Ruby code"),
    ("require_relative", "loads arbitrary Ruby code"),
    ("load", "loads arbitrary Ruby code"),
    ("eval", "evaluates hidden code"),
    ("instance_eval", "evaluates hidden code"),
    ("class_eval", "evaluates hidden code"),
    ("module_eval", "evaluates hidden code"),
    ("send", "calls arbitrary methods"),
    ("__send__", "calls arbitrary methods"),
    ("public_send", "calls arbitrary methods"),
    ("const_get", "reaches arbitrary classes"),
    ("ObjectSpace", "reaches arbitrary objects"),
    ("ENV", "reads environment secrets"),
    ("exit", "terminates the Sonic Pi runtime"),
    ("exit!", "terminates the Sonic Pi runtime"),
    ("abort", "terminates the Sonic Pi runtime"),
    ("at_exit", "hooks runtime shutdown"),
    ("trap", "hooks signals"),
    ("run_file", "reads and runs files"),
    ("load_buffer", "reads files"),
];

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// True if `word` occurs in `code` as a whole identifier (or, for symbols, anywhere).
fn contains_token(code: &str, word: &str) -> bool {
    if !word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return code.contains(word);
    }
    code.match_indices(word).any(|(i, _)| {
        let before = code[..i].chars().next_back();
        let after = code[i + word.len()..].chars().next();
        // Whole identifiers only: `osc_send` and `system_volume` are not `send`/`system`,
        // but `x.send`, `::File` and `exit!` are.
        before.is_none_or(|c| !is_ident_char(c))
            && after.is_none_or(|c| !is_ident_char(c) && c != '?')
    })
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PolicyFinding {
    pub token: &'static str,
    pub reason: &'static str,
}

pub fn policy_findings(code: &str) -> Vec<PolicyFinding> {
    BLOCKED
        .iter()
        .filter(|(t, _)| contains_token(code, t))
        .map(|&(token, reason)| PolicyFinding { token, reason })
        .collect()
}

pub fn policy_error(findings: &[PolicyFinding]) -> Error {
    let list: Vec<String> = findings
        .iter()
        .map(|f| format!("`{}` ({})", f.token, f.reason))
        .collect();
    Error::new(
        ErrorCode::PolicyViolation,
        format!(
            "code uses host-access APIs blocked by the default guard rail: {}",
            list.join(", ")
        ),
    )
    .with_hint(
        "Rewrite using Sonic Pi's music functions only (comments mentioning these words also \
         trigger this check). Do not try to work around it; if host access is really needed, ask \
         the user. This is a guard rail, not a security sandbox.",
    )
}

/// Literal `amp:` values above this are flagged (Sonic Pi's default is 1).
pub const LOUD_AMP: f64 = 2.0;

/// Best effort: catches literal values only. Sonic Pi's own mixer limiter is the real protection.
pub fn amplitude_warnings(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    if code.contains("set_volume!") {
        out.push(
            "set_volume! changes the master volume for everything; keep it at or below 1".into(),
        );
    }
    for (i, line) in code.lines().enumerate() {
        for (pos, _) in line.match_indices("amp:") {
            let num: String = line[pos + 4..]
                .trim_start()
                .trim_start_matches(['(', '+'])
                .chars()
                .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '_' | 'e' | 'E'))
                .filter(|c| *c != '_')
                .collect();
            if let Ok(v) = num.parse::<f64>() {
                if v > LOUD_AMP {
                    out.push(format!(
                        "line {}: amp: {v} is loud (default 1, values above {LOUD_AMP} risk clipping and hearing damage)",
                        i + 1
                    ));
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct SyntaxCheck {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Compile-only check (`ruby -c`) using Sonic Pi's own bundled Ruby: same parser version as the
/// runtime, never executes the code.
pub async fn ruby_syntax_check(ruby: &Path, code: &str) -> Result<SyntaxCheck> {
    let unavailable = |m: String| Error::new(ErrorCode::ValidatorUnavailable, m);
    let mut child = tokio::process::Command::new(ruby)
        .args(["--disable=gems", "-c", "-"])
        // Don't let RUBYOPT/RUBYLIB etc. change what the checker loads.
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| unavailable(format!("cannot start {}: {e}", ruby.display())))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| unavailable("no stdin".into()))?;
    stdin
        .write_all(code.as_bytes())
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    drop(stdin);
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| unavailable("ruby -c timed out".into()))?
        .map_err(|e| unavailable(e.to_string()))?;
    if out.status.success() {
        Ok(SyntaxCheck {
            ok: true,
            message: None,
        })
    } else {
        // stderr looks like "<path to ruby>: -:2: syntax error..."; keep it from "line 2".
        let raw = String::from_utf8_lossy(&out.stderr);
        let msg = match raw.find("-:") {
            Some(i) => format!("line {}", &raw[i + 2..]),
            None => raw.into_owned(),
        };
        Ok(SyntaxCheck {
            ok: false,
            message: Some(msg.trim().chars().take(2000).collect()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_checks() {
        assert!(check_input("play 60", 100).is_ok());
        for bad in ["", "  \n", "play 60\0", "play 60\n__END__\njunk"] {
            assert_eq!(
                check_input(bad, 100).unwrap_err().code,
                ErrorCode::InvalidInput
            );
        }
        assert_eq!(
            check_input("play 60", 3).unwrap_err().code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn music_code_passes_policy() {
        let code = "use_bpm 120\nlive_loop :drums do\n  sample :bd_haus, amp: 1.5\n  with_fx :echo do\n    play scale(:e3, :minor_pentatonic).choose, release: 0.3\n  end\n  sleep 0.5\nend\nosc_send \"localhost\", 4560, \"/x\"\nsystem_volume = 2 # not a call\n";
        assert_eq!(policy_findings(code), vec![]);
    }

    #[test]
    fn host_access_is_flagged() {
        for (code, token) in [
            ("system('rm -rf /')", "system"),
            ("x = `ls`", "`"),
            ("File.read('/etc/passwd')", "File"),
            ("::File.write('x', 'y')", "File"),
            ("require 'socket'", "require"),
            ("Kernel.exec 'sh'", "exec"),
            ("puts ENV['HOME']", "ENV"),
            ("1.send(:exit)", "send"),
            ("%x(ls)", "%x"),
        ] {
            let f = policy_findings(code);
            assert!(
                f.iter().any(|x| x.token == token),
                "{code} should flag {token}: {f:?}"
            );
        }
    }

    #[test]
    fn loud_amp_is_warned() {
        assert_eq!(
            amplitude_warnings("play 60, amp: 1\nsample :bd, amp: 0.5").len(),
            0
        );
        let w = amplitude_warnings("play 60, amp: 8");
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("line 1"));
        for loud in ["amp: 1e9", "amp: 2_000", "amp: +50", "amp: (50)"] {
            assert_eq!(amplitude_warnings(loud).len(), 1, "{loud}");
        }
    }
}
