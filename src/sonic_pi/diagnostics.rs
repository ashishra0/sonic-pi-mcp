//! `doctor`: step-by-step setup and connectivity checks. Only checks that actually ran and
//! passed are reported as passed.

use serde::Serialize;

use crate::sonic_pi::SonicPi;
use crate::sonic_pi::connection::Snapshot;
use crate::sonic_pi::discovery::Source;
use crate::sonic_pi::logs::{self, EngineHealth};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// True when no check failed.
    pub ok: bool,
    pub checks: Vec<Check>,
    pub connection: Snapshot,
}

impl DoctorReport {
    pub fn render_text(&self) -> String {
        let mut s = String::new();
        for c in &self.checks {
            let mark = match c.status {
                CheckStatus::Pass => "✓",
                CheckStatus::Warn => "!",
                CheckStatus::Fail => "✗",
                CheckStatus::Skip => "-",
            };
            s.push_str(&format!("{mark} {} — {}\n", c.name, c.detail));
        }
        s
    }
}

pub async fn doctor(sp: &SonicPi, via_mcp: bool) -> DoctorReport {
    let cfg = sp.connection().config();
    let mut checks = Vec::new();
    let mut add = |name, status, detail: String| {
        checks.push(Check {
            name,
            status,
            detail,
        })
    };

    match cfg.app_candidates().into_iter().find(|p| p.exists()) {
        Some(p) => add(
            "Sonic Pi installation found",
            CheckStatus::Pass,
            p.display().to_string(),
        ),
        None => add(
            "Sonic Pi installation found",
            CheckStatus::Warn,
            "not in the default locations; pass --sonic-pi-app to enable syntax validation".into(),
        ),
    }

    let log_dir = cfg.log_dir();
    let log_dir_ok = log_dir.is_dir();
    add(
        "Sonic Pi log directory readable",
        if log_dir_ok {
            CheckStatus::Pass
        } else {
            CheckStatus::Fail
        },
        if log_dir_ok {
            log_dir.display().to_string()
        } else {
            format!(
                "{} missing: start Sonic Pi once, or pass --sonic-pi-home",
                log_dir.display()
            )
        },
    );

    let found = sp.discover().await;
    let ep = found.chosen.clone();
    if cfg!(unix) && cfg.process_scan && cfg.endpoint_override.is_none() {
        let running = ep.as_ref().is_some_and(|e| e.source == Source::ProcessArgs);
        add(
            "Sonic Pi process running",
            if running {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            if running {
                format!("pid {}", ep.as_ref().and_then(|e| e.pid).unwrap_or(0))
            } else {
                "spider-server.rb not found: start Sonic Pi".into()
            },
        );
    } else {
        add(
            "Sonic Pi process running",
            CheckStatus::Skip,
            "process scan disabled or unsupported on this OS".into(),
        );
    }

    match &ep {
        Some(e) => add(
            "Runtime configuration discovered",
            CheckStatus::Pass,
            format!(
                "spider port {} and token from {:?}",
                e.spider_port, e.source
            ),
        ),
        None => add(
            "Runtime configuration discovered",
            CheckStatus::Fail,
            found.notes.join("; "),
        ),
    }

    let handshake = if ep.is_some() {
        Some(sp.reconnect().await)
    } else {
        None
    };
    match &handshake {
        Some(Ok(snap)) => {
            let v = snap
                .runtime
                .as_ref()
                .map(|r| format!("{} (Ruby {})", r.sonic_pi_version, r.ruby_version));
            add(
                "Runtime handshake verified",
                CheckStatus::Pass,
                v.unwrap_or_default(),
            );
        }
        Some(Err(e)) => add(
            "Runtime handshake verified",
            CheckStatus::Fail,
            e.to_string(),
        ),
        None => add(
            "Runtime handshake verified",
            CheckStatus::Skip,
            "no runtime to contact".into(),
        ),
    }

    let health = logs::read_tail(&log_dir.join(logs::SPIDER_LOG), 1024 * 1024)
        .map(|t| logs::engine_health(&t))
        .unwrap_or(EngineHealth::Unknown);
    match health {
        EngineHealth::Ready => add("Audio engine initialised", CheckStatus::Pass, "spider.log reports the engine booted".into()),
        EngineHealth::Failed => add(
            "Audio engine initialised",
            CheckStatus::Fail,
            "Sonic Pi gave up initialising audio ('reinit still incomplete'): quit and relaunch Sonic Pi".into(),
        ),
        EngineHealth::Unknown => add("Audio engine initialised", CheckStatus::Warn, "could not determine from spider.log".into()),
    }

    if via_mcp {
        add(
            "MCP transport operational",
            CheckStatus::Pass,
            "this report was delivered over MCP".into(),
        );
    } else {
        add(
            "MCP transport operational",
            CheckStatus::Skip,
            "not testable from the CLI; call the sonic_pi_doctor tool from your MCP client".into(),
        );
    }

    DoctorReport {
        ok: checks.iter().all(|c| c.status != CheckStatus::Fail),
        checks,
        connection: sp.connection().snapshot(),
    }
}
