//! MCP resources: a workflow guide, reference sheets generated from the installed Sonic Pi,
//! and Sonic Pi's bundled example pieces.

use rmcp::ErrorData;
use rmcp::model::{ReadResourceResponse, ReadResourceResult, Resource, ResourceContents};

use crate::knowledge::{self, Catalog};
use crate::sonic_pi::SonicPi;

const GUIDE_URI: &str = "sonic-pi://guide/workflow";
const REFS: &[(&str, &str, &str)] = &[
    (
        "synths",
        "Synths",
        "Every synth in the installed Sonic Pi with its key parameters",
    ),
    (
        "effects",
        "Effects (FX)",
        "Every effect with its key parameters",
    ),
    ("samples", "Samples", "Built-in samples by group"),
    (
        "scales-and-chords",
        "Scales and chords",
        "Scale and chord names with intervals",
    ),
];
const EXAMPLE_PREFIX: &str = "sonic-pi://examples/";

const GUIDE: &str = "# Live-coding Sonic Pi through MCP

1. **Structure**: one `live_loop` per musical part (`:drums`, `:bass`, `:chords`, `:lead`). Start
   with `use_bpm N`. Sync followers to a clock/drum loop: `live_loop :bass, sync: :drums do`.
2. **Timing**: every `live_loop` must `sleep` (total sleep = loop length in beats). Keep loop
   lengths musical (1, 2, 4, 8, 16 beats) unless you want phasing.
3. **Changing music**: re-run code that redefines a loop with the same name. It hot-swaps at its
   next iteration while other loops keep playing. Loops you leave out keep playing. To remove a
   loop, redefine it with `stop` as its body.
4. **Variety**: `.tick` / `.look` on rings, `choose`, `rrand`, `one_in`, `use_random_seed`.
5. **Sound design**: check names and options with list_catalog / get_parameters
   before using them. `*_slide` options + `control` change sounds while playing.
6. **Safety**: keep `amp` at or below 1 (default 1). You cannot hear the result, so ask the user.
7. **Results**: `completed`/`running` = playing; `error` = fix the reported line and re-run;
   `unconfirmed` = don't blindly resend, check sonic_pi_status / sonic_pi_logs.
";

pub fn list(sp: &SonicPi) -> Vec<Resource> {
    let mut v = vec![
        Resource::new(GUIDE_URI, "Agent workflow guide")
            .with_description(
                "How to structure, change and debug live music in Sonic Pi via this server",
            )
            .with_mime_type("text/markdown"),
    ];
    // Reference sheets and examples need an installation; don't run Ruby just to list them.
    if let Ok(root) = sp.knowledge().resources_root() {
        for (id, name, desc) in REFS {
            v.push(
                Resource::new(format!("sonic-pi://reference/{id}"), *name)
                    .with_description(*desc)
                    .with_mime_type("text/markdown"),
            );
        }
        if let Ok(examples) = knowledge::list_examples(&knowledge::examples_dir(&root)) {
            for e in examples {
                let title = if e.title.is_empty() {
                    e.id.clone()
                } else {
                    format!("{} ({})", e.title, e.id)
                };
                v.push(
                    Resource::new(format!("{EXAMPLE_PREFIX}{}", e.id), title)
                        .with_description(format!(
                            "Sonic Pi bundled example, category {}",
                            e.category
                        ))
                        .with_mime_type("text/x-ruby"),
                );
            }
        }
    }
    v
}

fn params_line(s: &knowledge::Sound) -> String {
    let names: Vec<&str> = s
        .params
        .iter()
        .map(|p| p.name.as_str())
        .filter(|n| {
            !matches!(
                *n,
                "amp"
                    | "pan"
                    | "attack"
                    | "decay"
                    | "sustain"
                    | "release"
                    | "attack_level"
                    | "decay_level"
                    | "sustain_level"
                    | "env_curve"
                    | "mix"
                    | "pre_amp"
                    | "pre_mix"
            )
        })
        .take(12)
        .collect();
    names.join(", ")
}

fn render(id: &str, c: &Catalog) -> Option<String> {
    let mut s = String::new();
    match id {
        "synths" | "effects" => {
            let (title, list, usage) = if id == "synths" {
                ("Synths", &c.synths, "use_synth :name")
            } else {
                ("Effects", &c.fx, "with_fx :name do ... end")
            };
            s += &format!(
                "# {title} (Sonic Pi {}) — usage: `{usage}`\n\n",
                c.sonic_pi_version
            );
            for x in list {
                s += &format!(
                    "- **:{}** — {}. Opts: {}\n",
                    x.name,
                    knowledge::summary(&x.doc),
                    params_line(x)
                );
            }
        }
        "samples" => {
            s += &format!(
                "# Samples (Sonic Pi {}) — usage: `sample :name`\n",
                c.sonic_pi_version
            );
            for g in &c.sample_groups {
                s += &format!(
                    "\n## {} — {}\n{}\n",
                    g.name,
                    g.desc,
                    g.samples
                        .iter()
                        .map(|x| format!(":{x}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
        }
        "scales-and-chords" => {
            s += &format!(
                "# Scales (Sonic Pi {}) — `scale(:c4, :name)`\n\n",
                c.sonic_pi_version
            );
            for (k, v) in &c.scales {
                s += &format!("- :{k} {v:?}\n");
            }
            s += "\n# Chords — `chord(:c4, :name)`\n\n";
            for (k, v) in &c.chords {
                s += &format!("- :{k} {v:?}\n");
            }
        }
        _ => return None,
    }
    Some(s)
}

fn text(uri: &str, body: String, mime: &str) -> ReadResourceResponse {
    let contents = ResourceContents::TextResourceContents {
        uri: uri.to_string(),
        mime_type: Some(mime.to_string()),
        text: body,
        meta: None,
    };
    ReadResourceResult::new(vec![contents]).into()
}

pub async fn read(sp: &SonicPi, uri: &str) -> Result<ReadResourceResponse, ErrorData> {
    let not_found = |m: String| ErrorData::invalid_params(m, None);
    if uri == GUIDE_URI {
        return Ok(text(uri, GUIDE.to_string(), "text/markdown"));
    }
    if let Some(id) = uri.strip_prefix("sonic-pi://reference/") {
        let cat = sp
            .knowledge()
            .catalog()
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        return render(id, &cat)
            .map(|b| text(uri, b, "text/markdown"))
            .ok_or_else(|| not_found(format!("unknown resource {uri}")));
    }
    if let Some(id) = uri.strip_prefix(EXAMPLE_PREFIX) {
        let root = sp
            .knowledge()
            .resources_root()
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        let code = knowledge::read_example(&knowledge::examples_dir(&root), id)
            .map_err(|e| not_found(e.to_string()))?;
        return Ok(text(uri, code, "text/x-ruby"));
    }
    Err(not_found(format!("unknown resource {uri}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_sheets_render_from_catalog() {
        let c = knowledge::fixture();
        let synths = render("synths", &c).unwrap();
        assert!(synths.contains("**:tb303**") && synths.contains("cutoff"));
        assert!(render("samples", &c).unwrap().contains(":loop_amen"));
        assert!(
            render("scales-and-chords", &c)
                .unwrap()
                .contains(":minor_pentatonic")
        );
        assert!(render("nope", &c).is_none());
    }
}
