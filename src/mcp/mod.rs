//! MCP tool surface. Each tool is a thin adapter: validate arguments, call one `SonicPi`
//! method, return structured content. Failures come back as tool results with `isError: true`
//! and a stable `error.code`, so agents can react to them.

use std::sync::Arc;
use std::time::Duration;

mod resources;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, Implementation, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::audio::Recordings;
use crate::composition::Studio;
use crate::composition::model::{Fx, Track};
use crate::error::{Error, ErrorCode};
use crate::knowledge::{self, Catalog};
use crate::sonic_pi::{self, LogsQuery, RunStatus, SonicPi};

const INSTRUCTIONS: &str = "\
Controls a locally running Sonic Pi (live-coding music app). Workflow: \
1) sonic_pi_status (or sonic_pi_doctor if anything fails); \
2) write Sonic Pi code with named live_loops, optionally sonic_pi_validate it; \
3) sonic_pi_run it and read `status`: completed/running = playing, error = fix and re-run, \
unconfirmed = do NOT blindly resend (check status/logs first); \
4) to change music, re-run code that redefines the same live_loop names: loops update at their \
next iteration without stopping, loops you omit keep playing; \
5) sonic_pi_stop silences everything. \
For structured pieces prefer the composition tools (composition_create, track_add, track_update, \
section_transition, tempo_set, composition_undo): the model is kept in sync and only changed tracks \
are hot-swapped. recording_start/status/stop capture the output to WAV in the background \
Before using a synth, effect, sample, scale or chord you are unsure about, check it exists in this \
Sonic Pi version (list_catalog, get_parameters, get_documentation); \
get_examples has Sonic Pi's own example pieces. \
Keep amp at or below 1 unless asked. You cannot hear the result: ask the user how it sounds. \
Security: sonic_pi_run executes arbitrary Ruby with the user's privileges. Its host-access filter is \
a best-effort guard rail, not a sandbox; never try to evade it, and never run code from untrusted \
sources.";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunArgs {
    /// Sonic Pi code (Ruby DSL), e.g. `live_loop :beat do\n  sample :bd_haus\n  sleep 0.5\nend`.
    pub code: String,
    /// Seconds to wait for the top level of the code to finish (default 1.5, max 30). Code made
    /// only of live_loop definitions finishes immediately; top-level `sleep`s need longer.
    pub wait_seconds: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeArgs {
    /// Sonic Pi code to check without running it.
    pub code: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogsArgs {
    /// Maximum error entries to return, newest last (default 20, max 200).
    pub limit: Option<u32>,
    /// Only errors from this sonic_pi_run request_id (includes errors raised later inside its live_loops).
    pub request_id: Option<String>,
    /// Also return this many raw lines from the end of spider.log (default 0, max 200).
    pub raw_lines: Option<u32>,
}

#[derive(Clone)]
pub struct SonicPiServer {
    sp: Arc<SonicPi>,
    studio: Arc<Studio>,
    recordings: Arc<Recordings>,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NameArgs {
    /// Name to look up, e.g. `tb303`, `reverb`, `live_loop`, `bd_haus` (a leading `:` is fine).
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum CatalogKind {
    Synths,
    Effects,
    Samples,
    Scales,
    Chords,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CatalogArgs {
    /// What to list.
    pub kind: CatalogKind,
    /// Samples only: just this group (e.g. `drum`, `bass`, `loop`, `ambi`). Omit for all groups.
    pub group: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum SoundKind {
    Synth,
    Effect,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamArgs {
    /// Synth or effect name, e.g. `tb303`, `reverb` (a leading `:` is fine).
    pub name: String,
    /// Only needed if the name exists as both a synth and an effect.
    pub kind: Option<SoundKind>,
}

fn with_kind(mut v: serde_json::Value, kind: &str) -> serde_json::Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("kind".into(), serde_json::Value::from(kind));
    }
    v
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExampleArgs {
    /// Example id from the listing (e.g. `magician/acid`, or just `acid`). Omit to list all.
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateArgs {
    /// Composition name: lowercase letters, digits, single underscores (e.g. `night_drive`).
    pub name: String,
    /// Tempo in BPM (20-400).
    pub bpm: f64,
    /// Root note of the key, e.g. `a3` (default `c3`). Track bodies can use it as `root`.
    pub root: Option<String>,
    /// Scale name, e.g. `minor` (default `major`; see list_catalog). Track bodies can use it as `mode`.
    pub mode: Option<String>,
    /// Beats per bar (default 4). New tracks start on a bar.
    pub beats_per_bar: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetArgs {
    /// Also return the full generated Sonic Pi program.
    pub include_code: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadArgs {
    /// Saved composition to open. Omit to list saved compositions.
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackAddArgs {
    /// Track name, e.g. `kick`, `bass`, `pad`.
    pub name: String,
    /// Sonic Pi code for ONE loop iteration; must `sleep` (total = loop length in beats). The
    /// composition's key is available as `root` and `mode`: `play scale(root, mode).choose`.
    pub body: String,
    /// Synth for `play` in this track (see list_catalog).
    pub synth: Option<String>,
    /// Effects chain, outermost first.
    pub fx: Option<Vec<Fx>>,
    /// Track volume 0-2 (default 1).
    pub amp: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackUpdateArgs {
    pub name: String,
    /// New loop body (replaces the old one at the loop's next iteration).
    pub body: Option<String>,
    /// New synth, or `none` to remove.
    pub synth: Option<String>,
    /// New volume 0-2.
    pub amp: Option<f64>,
    /// true to mute, false to unmute. The loop keeps running silently, so it stays in time.
    pub muted: Option<bool>,
    /// true to solo, false to unsolo. While any track is soloed, only soloed tracks are audible.
    pub solo: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackNameArgs {
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TempoArgs {
    /// New tempo in BPM.
    pub bpm: f64,
    /// Optionally also change the root note (e.g. `d3`).
    pub root: Option<String>,
    /// Optionally also change the scale (e.g. `dorian`).
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectArgs {
    /// Track to change.
    pub track: String,
    /// Effect name (see list_catalog), e.g. `reverb`.
    pub effect: String,
    /// Numeric options (see get_parameters), e.g. `{"room": 0.8}`.
    pub opts: Option<std::collections::BTreeMap<String, f64>>,
    /// true to remove this effect from the track instead.
    pub remove: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SectionArgs {
    /// Section to switch to (e.g. `intro`, `drop`). Omit or `all` to hear every track.
    pub name: Option<String>,
    /// Define (or redefine) the section as exactly these audible tracks.
    pub tracks: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordStartArgs {
    /// Safety limit: the recording stops itself after this many seconds (1-14400). Doubles as a
    /// timer: max_seconds 30 captures a 30 s preview without calling recording_stop.
    pub max_seconds: f64,
    /// File name without extension (a-z, 0-9, - and _). Default: `rec-<timestamp>`.
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnalyzeArgs {
    /// Recording name (default: the latest).
    pub recording: Option<String>,
}

fn op<T: Serialize>(r: crate::error::Result<T>) -> CallToolResult {
    match r {
        Ok(v) => success(&v),
        Err(e) => failure(&e),
    }
}

fn short_list(sounds: &[knowledge::Sound]) -> Vec<serde_json::Value> {
    sounds
        .iter()
        .map(|s| json!({ "name": s.name, "summary": knowledge::summary(&s.doc), "introduced": s.introduced }))
        .collect()
}

fn to_json<T: Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v)
        .unwrap_or_else(|e| json!({ "error": { "code": "INTERNAL", "message": e.to_string() } }))
}

fn success<T: Serialize>(v: &T) -> CallToolResult {
    CallToolResult::structured(to_json(v))
}

fn failure(e: &Error) -> CallToolResult {
    CallToolResult::structured_error(json!({ "error": to_json(e) }))
}

fn invalid(msg: impl Into<String>) -> CallToolResult {
    failure(&Error::new(ErrorCode::InvalidInput, msg))
}

/// Stop waiting when the client cancels the request, so cancelled calls don't hold the server
/// (e.g. during shutdown). Anything already sent to Sonic Pi is not undone.
async fn cancellable(
    ct: CancellationToken,
    fut: impl Future<Output = CallToolResult>,
) -> CallToolResult {
    tokio::select! {
        r = fut => r,
        () = ct.cancelled() => CallToolResult::structured_error(json!({
            "error": { "code": "CANCELLED", "message": "request cancelled by the client" }
        })),
    }
}

/// For operations that change Sonic Pi or the composition. A client cancel returns at once, but the
/// operation itself runs to completion: dropping it half-way (after code was sent, before the model
/// was committed) would leave the composition model out of sync with what is actually playing.
async fn detached(
    ct: CancellationToken,
    fut: impl Future<Output = CallToolResult> + Send + 'static,
) -> CallToolResult {
    let handle = tokio::spawn(fut);
    tokio::select! {
        r = handle => r.unwrap_or_else(|e| failure(&Error::new(ErrorCode::Internal, format!("operation failed: {e}")))),
        () = ct.cancelled() => CallToolResult::structured_error(json!({
            "error": {
                "code": "CANCELLED",
                "message": "request cancelled by the client; the change itself still completes so the model stays consistent",
                "hint": "check composition_get or sonic_pi_status"
            }
        })),
    }
}

#[tool_router]
impl SonicPiServer {
    /// The recordings manager, so the process can stop a running take when it exits.
    pub fn recordings(&self) -> Arc<Recordings> {
        self.recordings.clone()
    }

    pub fn new(sp: Arc<SonicPi>) -> Self {
        Self {
            studio: Arc::new(Studio::new(sp.clone())),
            recordings: Arc::new(Recordings::new(sp.clone())),
            sp,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        title = "Sonic Pi status",
        description = "Get the Sonic Pi connection state (ready, degraded, unavailable, ...), runtime version, \
                       audio engine health and last error. Rediscovers Sonic Pi automatically if it was \
                       launched or restarted. Call this first.",
        annotations(
            title = "Sonic Pi status",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_status(&self, ct: CancellationToken) -> CallToolResult {
        cancellable(ct, async { success(&self.sp.status().await) }).await
    }

    #[tool(
        title = "Discover Sonic Pi",
        description = "Look for a running Sonic Pi and report where its port and auth token were found \
                       (token is never shown). Does not contact Sonic Pi; use sonic_pi_reconnect to verify.",
        annotations(
            title = "Discover Sonic Pi",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_discover(&self) -> CallToolResult {
        success(&self.sp.discover().await)
    }

    #[tool(
        title = "Run Sonic Pi code",
        description = "Run Sonic Pi code. Returns `status`: `completed` (evaluated; live_loops now playing), \
                          `running` (top level still evaluating), `error` (Sonic Pi reported a syntax/runtime \
                          error with line number: fix and re-run), or `unconfirmed` (no acknowledgement: it may \
                          or may not be playing, do NOT resend blindly). Re-running code with the same \
                          live_loop names hot-swaps them in time. Host-access Ruby (system, File, require, ...) \
                          is rejected by default.",
        annotations(
            title = "Run Sonic Pi code",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_run(
        &self,
        Parameters(args): Parameters<RunArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let wait = match args.wait_seconds {
            None => sonic_pi::DEFAULT_WAIT,
            Some(s) if s.is_finite() && (0.0..=sonic_pi::MAX_WAIT.as_secs_f64()).contains(&s) => {
                Duration::from_secs_f64(s)
            }
            Some(s) => return invalid(format!("wait_seconds {s} must be between 0 and 30")),
        };
        cancellable(ct, async {
            match self.sp.run(&args.code, wait).await {
                Ok(report) if report.status == RunStatus::Error => {
                    CallToolResult::structured_error(to_json(&report))
                }
                Ok(report) => success(&report),
                Err(e) => failure(&e),
            }
        })
        .await
    }

    #[tool(
        title = "Stop all Sonic Pi code",
        description = "Stop all running Sonic Pi code and live_loops immediately (like the Stop button). \
                          Safe to call repeatedly. `confirmed` is true when Sonic Pi answered after the stop.",
        annotations(
            title = "Stop all Sonic Pi code",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_stop(&self, ct: CancellationToken) -> CallToolResult {
        let studio = self.studio.clone();
        let sp = self.sp.clone();
        detached(ct, async move {
            match sp.stop().await {
                Ok(r) => {
                    studio.on_global_stop().await;
                    success(&r)
                }
                Err(e) => failure(&e),
            }
        })
        .await
    }

    #[tool(
        title = "Validate Sonic Pi code",
        description = "Check Sonic Pi code without running it: size limits, the best-effort host-access filter (not a sandbox), a Ruby \
                       syntax check with Sonic Pi's own bundled Ruby, and loud-amplitude warnings. Best-effort: \
                       unknown synth/sample names and timing mistakes are only found by running. See `limitations`.",
        annotations(
            title = "Validate Sonic Pi code",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_validate(&self, Parameters(args): Parameters<CodeArgs>) -> CallToolResult {
        success(&self.sp.validate(&args.code).await)
    }

    #[tool(
        title = "Sonic Pi runtime errors",
        description = "Read recent Sonic Pi runtime errors from its log (syntax errors, runtime errors including \
                       ones raised later inside live_loops, rejected tokens), optionally filtered to one \
                       sonic_pi_run request_id. Use after `unconfirmed` or when the music stops unexpectedly.",
        annotations(
            title = "Sonic Pi runtime errors",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_logs(&self, Parameters(args): Parameters<LogsArgs>) -> CallToolResult {
        let limit = args.limit.unwrap_or(20);
        let raw = args.raw_lines.unwrap_or(0);
        if limit > 200 || raw > 200 {
            return invalid("limit and raw_lines must be at most 200");
        }
        let q = LogsQuery {
            limit: limit as usize,
            request_id: args.request_id,
            raw_lines: raw as usize,
        };
        match self.sp.logs(&q) {
            Ok(r) => success(&r),
            Err(e) => failure(&e),
        }
    }

    #[tool(
        title = "Reconnect to Sonic Pi",
        description = "Force rediscovery and a fresh handshake with Sonic Pi, discarding cached credentials. \
                          Use after restarting Sonic Pi or when status shows an error. Never replays earlier code.",
        annotations(
            title = "Reconnect to Sonic Pi",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_reconnect(&self, ct: CancellationToken) -> CallToolResult {
        cancellable(ct, async {
            match self.sp.reconnect().await {
                Ok(s) => success(&s),
                Err(e) => failure(&e),
            }
        })
        .await
    }

    #[tool(
        title = "Diagnose Sonic Pi setup",
        description = "Diagnose setup problems step by step (installation, process, credentials, handshake, \
                       audio engine) with a fix for each failure. Use when anything else fails.",
        annotations(
            title = "Diagnose Sonic Pi setup",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn sonic_pi_doctor(&self, ct: CancellationToken) -> CallToolResult {
        cancellable(ct, async {
            success(&sonic_pi::diagnostics::doctor(&self.sp, true).await)
        })
        .await
    }

    async fn with_catalog(
        &self,
        f: impl FnOnce(&Catalog) -> Result<serde_json::Value, Error>,
    ) -> CallToolResult {
        match self.sp.knowledge().catalog().await {
            Ok(cat) => match f(&cat) {
                Ok(mut v) => {
                    if let Some(o) = v.as_object_mut() {
                        o.insert("sonic_pi_version".into(), json!(cat.sonic_pi_version));
                    }
                    CallToolResult::structured(v)
                }
                Err(e) => failure(&e),
            },
            Err(e) => failure(&e),
        }
    }

    #[tool(
        title = "List synths, effects, samples, scales or chords",
        description = "List what the installed Sonic Pi version provides: `kind` = `synths` (use with \
                       `use_synth :name`), `effects` (`with_fx :name do ... end`), `samples` (`sample :name`; \
                       optional `group` such as drum, bass, loop, ambi), `scales` (`scale(:e3, :minor_pentatonic)`) \
                       or `chords` (`chord(:a3, :m7)`). Works even when Sonic Pi is not running.",
        annotations(
            title = "List synths, effects, samples, scales or chords",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_catalog(&self, Parameters(a): Parameters<CatalogArgs>) -> CallToolResult {
        self.with_catalog(|c| match a.kind {
            CatalogKind::Synths => Ok(json!({ "kind": "synths", "count": c.synths.len(), "synths": short_list(&c.synths) })),
            CatalogKind::Effects => Ok(json!({ "kind": "effects", "count": c.fx.len(), "effects": short_list(&c.fx) })),
            CatalogKind::Scales => Ok(json!({ "kind": "scales", "count": c.scales.len(), "scales": c.scales })),
            CatalogKind::Chords => Ok(json!({ "kind": "chords", "count": c.chords.len(), "chords": c.chords })),
            CatalogKind::Samples => {
                let groups: Vec<_> = match &a.group {
                    None => c.sample_groups.iter().collect(),
                    Some(g) => {
                        let g = knowledge::normalize(g);
                        let found: Vec<_> = c.sample_groups.iter().filter(|x| x.name == g).collect();
                        if found.is_empty() {
                            let names = c.sample_groups.iter().map(|x| x.name.as_str());
                            return Err(Error::new(ErrorCode::NotFound, format!("no sample group `{}`", knowledge::clip(&g)))
                                .with_hint(format!("groups: {}", names.collect::<Vec<_>>().join(", "))));
                        }
                        found
                    }
                };
                let count: usize = groups.iter().map(|g| g.samples.len()).sum();
                Ok(json!({ "kind": "samples", "count": count, "groups": groups }))
            }
        })
        .await
    }

    #[tool(
        title = "Get synth or effect parameters",
        description = "Full description and every parameter of one synth or effect (FX): default, valid range, \
                       whether it can slide (`*_slide` opts) and what it does. Use before setting options. \
                       `kind` (`synth` or `effect`) is only needed if a name exists as both.",
        annotations(
            title = "Get synth or effect parameters",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_parameters(&self, Parameters(a): Parameters<ParamArgs>) -> CallToolResult {
        self.with_catalog(|c| match a.kind {
            Some(SoundKind::Synth) => Ok(with_kind(to_json(c.synth(&a.name)?), "synth")),
            Some(SoundKind::Effect) => Ok(with_kind(to_json(c.effect(&a.name)?), "effect")),
            None => match c.synth(&a.name) {
                Ok(s) => Ok(with_kind(to_json(s), "synth")),
                Err(synth_err) => match c.effect(&a.name) {
                    Ok(f) => Ok(with_kind(to_json(f), "effect")),
                    Err(_) => Err(synth_err),
                },
            },
        })
        .await
    }

    #[tool(
        title = "Sonic Pi documentation",
        description = "Official Sonic Pi documentation for a language function (e.g. `live_loop`, `play`, `sync`, \
                       `with_fx`, `use_bpm`): summary, arguments, options and examples. Also accepts a synth, \
                       effect or sample name. Unknown names return suggestions.",
        annotations(
            title = "Sonic Pi documentation",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_documentation(&self, Parameters(a): Parameters<NameArgs>) -> CallToolResult {
        self.with_catalog(|c| {
            let n = knowledge::normalize(&a.name);
            if let Some(f) = c.function(&n) {
                let mut v = to_json(f);
                v["kind"] = json!("function");
                return Ok(v);
            }
            if let Ok(s) = c.synth(&n) {
                return Ok(json!({ "kind": "synth", "name": s.name, "doc": s.doc, "see": "get_parameters" }));
            }
            if let Ok(s) = c.effect(&n) {
                return Ok(json!({ "kind": "effect", "name": s.name, "doc": s.doc, "see": "get_parameters" }));
            }
            if let Some(g) = c.sample_groups.iter().find(|g| g.samples.contains(&n)) {
                return Ok(json!({ "kind": "sample", "name": n, "group": g.name, "group_description": g.desc,
                                  "usage": format!("sample :{n}") }));
            }
            let s = knowledge::suggest(&n, c.all_names());
            Err(Error::new(ErrorCode::NotFound, format!("nothing named `{n}` in this Sonic Pi version")).with_hint(
                if s.is_empty() { "try list_catalog (synths, effects or samples)".to_string() } else { format!("did you mean: {}?", s.join(", ")) },
            ))
        })
        .await
    }

    #[tool(
        title = "Sonic Pi example pieces",
        description = "Sonic Pi's own bundled example pieces. Without `name`, lists them (id + title); with `name`, \
                       returns the code. Good references for idiomatic live_loop structure.",
        annotations(
            title = "Sonic Pi example pieces",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_examples(&self, Parameters(a): Parameters<ExampleArgs>) -> CallToolResult {
        let root = match self.sp.knowledge().resources_root() {
            Ok(r) => r,
            Err(e) => return failure(&e),
        };
        let dir = knowledge::examples_dir(&root);
        match a.name {
            None => match knowledge::list_examples(&dir) {
                Ok(l) => success(&json!({ "count": l.len(), "examples": l })),
                Err(e) => failure(&Error::new(
                    ErrorCode::KnowledgeUnavailable,
                    format!("cannot list examples: {e}"),
                )),
            },
            Some(n) => match knowledge::read_example(&dir, &n) {
                Ok(code) => success(&json!({ "name": n, "code": code })),
                Err(e) => failure(&e),
            },
        }
    }

    // ---------------------------------------------------------------- Phase 2: compositions

    #[tool(
        title = "Create composition",
        description = "Start a new composition (the model becomes the source of truth; Sonic Pi code is \
                          generated from it). Then add tracks with track_add and start it with composition_play. \
                          Closes the currently open composition.",
        annotations(
            title = "Create composition",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn composition_create(&self, Parameters(a): Parameters<CreateArgs>) -> CallToolResult {
        op(self
            .studio
            .create(
                &a.name,
                a.bpm,
                a.root.as_deref().unwrap_or("c3"),
                a.mode.as_deref().unwrap_or("major"),
                a.beats_per_bar.unwrap_or(4),
            )
            .await)
    }

    #[tool(
        title = "Show composition",
        description = "Show the open composition: tempo, key, tracks (with effective volume after mute/solo/\
                          section), sections, sync state, undo/redo availability and history. include_code returns \
                          the generated Sonic Pi program.",
        annotations(
            title = "Show composition",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn composition_get(&self, Parameters(a): Parameters<GetArgs>) -> CallToolResult {
        op(self.studio.get(a.include_code.unwrap_or(false)).await)
    }

    #[tool(
        title = "Play composition",
        description = "Start (or resync) playback of the open composition in Sonic Pi. Tracks start on the next \
                          bar. While playing, every edit is applied live: only changed tracks are hot-swapped.",
        annotations(
            title = "Play composition",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn composition_play(&self, ct: CancellationToken) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move { op(studio.play().await) }).await
    }

    #[tool(
        title = "Stop composition",
        description = "Stop only this composition's loops (other Sonic Pi code keeps playing). Edits then only \
                          change the model until composition_play.",
        annotations(
            title = "Stop composition",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn composition_stop(&self, ct: CancellationToken) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move { op(studio.stop().await) }).await
    }

    #[tool(
        title = "Save composition",
        description = "Save the open composition to disk (JSON in the server's data directory).",
        annotations(
            title = "Save composition",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn composition_save(&self) -> CallToolResult {
        op(self.studio.save().await)
    }

    #[tool(
        title = "Open saved composition",
        description = "Open a saved composition by name (not played until composition_play). Without a name, \
                          lists saved compositions.",
        annotations(
            title = "Open saved composition",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn composition_load(&self, Parameters(a): Parameters<LoadArgs>) -> CallToolResult {
        match a.name {
            None => success(&json!({ "saved": self.studio.list_saved() })),
            Some(n) => op(self.studio.load(&n).await),
        }
    }

    #[tool(
        title = "Undo composition change",
        description = "Undo the last composition change (applied live if playing).",
        annotations(
            title = "Undo composition change",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn composition_undo(&self, ct: CancellationToken) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move { op(studio.undo().await) }).await
    }

    #[tool(
        title = "Redo composition change",
        description = "Redo the last undone composition change (applied live if playing).",
        annotations(
            title = "Redo composition change",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn composition_redo(&self, ct: CancellationToken) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move { op(studio.redo().await) }).await
    }

    #[tool(
        title = "Add track",
        description = "Add a track (one live_loop). `body` is Sonic Pi code for one iteration and must sleep; \
                          `root`/`mode` hold the composition's key. Synth/effect/sample names are checked against \
                          the installed Sonic Pi. If playing, the track starts on the next bar.",
        annotations(
            title = "Add track",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn track_add(
        &self,
        Parameters(a): Parameters<TrackAddArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let t = Track {
            name: a.name,
            body: a.body,
            synth: a.synth,
            fx: a.fx.unwrap_or_default(),
            amp: a.amp.unwrap_or(1.0),
            muted: false,
            solo: false,
        };
        let studio = self.studio.clone();
        detached(ct, async move { op(studio.track_add(t).await) }).await
    }

    #[tool(
        title = "Update track",
        description = "Change a track's body, synth, volume, mute and/or solo in one undoable step. If playing, \
                          only this track's loop is hot-swapped at its next iteration; other tracks keep playing \
                          undisturbed. Mute keeps the loop running silently, so it stays in time.",
        annotations(
            title = "Update track",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn track_update(
        &self,
        Parameters(a): Parameters<TrackUpdateArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move {
            op(studio
                .track_update(&a.name, a.body, a.synth, a.amp, a.muted, a.solo)
                .await)
        })
        .await
    }

    #[tool(
        title = "Remove track",
        description = "Remove a track (its loop stops at the end of its current iteration).",
        annotations(
            title = "Remove track",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn track_remove(
        &self,
        Parameters(a): Parameters<TrackNameArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move { op(studio.track_remove(&a.name).await) }).await
    }

    #[tool(
        title = "Set tempo and key",
        description = "Change the tempo (and optionally root note / scale) of the composition. Applied through \
                          Sonic Pi's shared state without redefining loops; each loop picks it up at its next \
                          iteration (loops of different lengths can be briefly out of phase).",
        annotations(
            title = "Set tempo and key",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tempo_set(
        &self,
        Parameters(a): Parameters<TempoArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move {
            op(studio.tempo_set(a.bpm, a.root, a.mode).await)
        })
        .await
    }

    #[tool(
        title = "Apply effect to track",
        description = "Add or replace an effect on a track (with numeric options checked against the installed \
                          Sonic Pi), or remove it with `remove: true`. Only that track is hot-swapped.",
        annotations(
            title = "Apply effect to track",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn effect_apply(
        &self,
        Parameters(a): Parameters<EffectArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let fx = Fx {
            name: a.effect,
            opts: a.opts.unwrap_or_default(),
        };
        let studio = self.studio.clone();
        detached(ct, async move {
            op(studio
                .effect_apply(&a.track, fx, a.remove.unwrap_or(false))
                .await)
        })
        .await
    }

    #[tool(
        title = "Switch section",
        description = "Switch the arrangement to a section: only that section's tracks are audible (others keep \
                          running silently, so everything stays in time). Pass `tracks` to define or redefine the \
                          section; omit `name` (or use `all`) to hear every track again.",
        annotations(
            title = "Switch section",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn section_transition(
        &self,
        Parameters(a): Parameters<SectionArgs>,
        ct: CancellationToken,
    ) -> CallToolResult {
        let studio = self.studio.clone();
        detached(ct, async move {
            op(studio.section_transition(a.name, a.tracks).await)
        })
        .await
    }

    // ---------------------------------------------------------------- Phase 4: audio feedback

    #[tool(
        title = "Start recording",
        description = "Start recording Sonic Pi's main output (24-bit WAV, written directly by Sonic Pi's audio \
                       engine). Returns immediately; the recording runs in the background until recording_stop or \
                       max_seconds. Independent of playback: sonic_pi_stop does NOT stop it. Disk use is ~1 GB per \
                       hour; refused if there isn't enough free space. One recording at a time.",
        annotations(
            title = "Start recording",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn recording_start(&self, Parameters(a): Parameters<RecordStartArgs>) -> CallToolResult {
        op(self.recordings.start(a.max_seconds, a.name).await)
    }

    #[tool(
        title = "Recording status",
        description = "Progress of the running recording (seconds and bytes on disk, Sonic Pi runtime errors and \
                       code run since it started) or the result of the last one: completed / interrupted (Sonic Pi \
                       or the server stopped mid-take; audio up to then is kept and the WAV repaired) / failed.",
        annotations(
            title = "Recording status",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn recording_status(&self) -> CallToolResult {
        op(self.recordings.status().await)
    }

    #[tool(
        title = "Stop recording",
        description = "Stop the running recording and finalise the WAV. Returns duration, format, path, level checks \
                       (peak, RMS, clipping, silence) and provenance (Sonic Pi version, code run while recording).",
        annotations(
            title = "Stop recording",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn recording_stop(&self) -> CallToolResult {
        op(self.recordings.stop().await)
    }

    #[tool(
        title = "Analyse audio file",
        description = "Detailed signal measurements of a finished recording (default: the latest): levels, clipping, \
                       silence, loudness curve, spectrum, onsets, estimated tempo and pitch. Measurements only, not a \
                       judgement of musical quality. Only this server's recordings can be analysed.",
        annotations(
            title = "Analyse audio file",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn audio_analyze(&self, Parameters(a): Parameters<AnalyzeArgs>) -> CallToolResult {
        op(self.recordings.analyse(a.recording.as_deref()).await)
    }
}

/// Make a generated input schema portable across MCP clients (some, e.g. Gemini function
/// declarations or OpenAI strict mode, reject type arrays and non-standard formats):
/// optional fields are expressed only by being absent from `required`, so `"type": ["x", "null"]`
/// becomes `"type": "x"`; `default: null` and non-standard `format`s (`double`, `uint32`, ...) go.
pub fn portable_schema(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(o) => {
            if let Some(serde_json::Value::Array(types)) = o.get_mut("type") {
                types.retain(|t| t != "null");
                if types.len() == 1 {
                    let t = types[0].clone();
                    o.insert("type".into(), t);
                }
            }
            if o.get("default").is_some_and(serde_json::Value::is_null) {
                o.remove("default");
            }
            let nonstandard = o.get("format").and_then(|f| f.as_str()).is_some_and(|f| {
                matches!(
                    f,
                    "double"
                        | "float"
                        | "int8"
                        | "int16"
                        | "int32"
                        | "int64"
                        | "uint"
                        | "uint8"
                        | "uint16"
                        | "uint32"
                        | "uint64"
                )
            });
            if nonstandard {
                o.remove("format");
            }
            for child in o.values_mut() {
                portable_schema(child);
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(portable_schema),
        _ => {}
    }
}

#[tool_handler]
impl ServerHandler for SonicPiServer {
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|v| v >= rmcp::model::ProtocolVersion::V_2026_07_28);
        let mut tools = self.tool_router.list_all();
        for t in &mut tools {
            let mut schema = serde_json::Value::Object((*t.input_schema).clone());
            portable_schema(&mut schema);
            if let serde_json::Value::Object(o) = schema {
                t.input_schema = Arc::new(o);
            }
        }
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Public),
        })
    }

    /// Tool calls go through the router as usual; argument errors (which rmcp reports as plain
    /// text) are given the same `{error: {code, message, hint}}` shape as every other error.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let response = self.tool_router.call(tcc).await?;
        if let rmcp::model::CallToolResponse::Complete(r) = &response {
            if r.is_error == Some(true) && r.structured_content.is_none() {
                let text = serde_json::to_value(&r.content)
                    .ok()
                    .and_then(|v| v[0]["text"].as_str().map(str::to_string))
                    .unwrap_or_else(|| "invalid arguments".into());
                return Ok(failure(
                    &Error::new(ErrorCode::InvalidInput, text)
                        .with_hint("check the arguments against the tool's input schema"),
                )
                .into());
            }
        }
        Ok(response)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(resources::list(
            &self.sp,
        )))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        resources::read(&self.sp, &request.uri).await
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new(
            "sonic-pi-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS)
    }
}
