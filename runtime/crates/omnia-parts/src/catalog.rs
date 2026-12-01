//! The catalogue of vetted parts, and how it is shown to the model.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path as FsPath;

use crate::manifest::Part;
use crate::{PartsError, Result};
use std::env;

/// Parts compiled in, so the runtime works before anything is installed and
/// tests need no filesystem. A deployed system loads `/usr/share/omnia/parts`
/// on top of these.
const BUILTIN: &[(&str, &str)] = &[
    ("snapshot.toml", include_str!("../parts/snapshot.toml")),
    ("schedule.toml", include_str!("../parts/schedule.toml")),
    (
        "verify-restore.toml",
        include_str!("../parts/verify-restore.toml"),
    ),
];

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    parts: BTreeMap<String, Part>,
}

impl Catalog {
    pub fn builtin() -> Result<Catalog> {
        let mut catalog = Catalog::default();
        for (origin, text) in BUILTIN {
            let part = Part::parse(text, origin)?;
            catalog.parts.insert(part.name.clone(), part);
        }
        Ok(catalog)
    }

    /// Load `*.toml` from a directory on top of what is already present.
    ///
    /// A later part with the same name replaces an earlier one, so an operator
    /// can override a shipped part without editing files they do not own.
    pub fn load_dir(&mut self, dir: &FsPath) -> Result<usize> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            // A missing parts directory is normal on a machine that has not
            // installed the package yet; the builtins still work.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => {
                return Err(PartsError::Manifest {
                    path: dir.display().to_string(),
                    reason: e.to_string(),
                })
            }
        };

        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "toml"))
            .collect();
        paths.sort();

        let mut loaded = 0;
        for path in paths {
            let text = fs::read_to_string(&path).map_err(|e| PartsError::Manifest {
                path: path.display().to_string(),
                reason: e.to_string(),
            })?;
            let part = Part::parse(&text, &path.display().to_string())?;
            self.parts.insert(part.name.clone(), part);
            loaded += 1;
        }
        Ok(loaded)
    }

    pub fn get(&self, name: &str) -> Result<&Part> {
        self.parts.get(name).ok_or_else(|| PartsError::UnknownPart {
            named: name.to_string(),
            available: self.names(),
        })
    }

    pub fn names(&self) -> Vec<String> {
        self.parts.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.parts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Binaries a part needs that are not on this machine.
    ///
    /// Checked before a plan is accepted. A capability built around a missing
    /// binary would install cleanly and then fail on its first scheduled run,
    /// which is the worst time to find out.
    pub fn missing_binaries(&self, part: &Part) -> Vec<String> {
        part.requires
            .iter()
            .filter(|binary| which(binary).is_none())
            .cloned()
            .collect()
    }

    /// Render the catalogue for the model's prompt.
    ///
    /// This belongs in the *stable* half of the prompt: it changes only when
    /// parts are installed, which is roughly never, so it is exactly the kind
    /// of large block the KV cache should be absorbing.
    ///
    /// Output is ordered (BTreeMap) so the text is byte-identical between runs.
    /// Iteration order that wobbled would silently invalidate the cache.
    pub fn render_for_prompt(&self) -> String {
        let mut out = String::new();
        for part in self.parts.values() {
            let _ = writeln!(out, "- {} — {}", part.name, part.summary);
            for param in &part.params {
                let requirement = if param.required {
                    "required".to_string()
                } else if let Some(default) = &param.default {
                    format!("optional, default {default}")
                } else {
                    "optional".to_string()
                };
                let kind = format!("{:?}", param.kind).to_lowercase();
                let values = if param.values.is_empty() {
                    String::new()
                } else {
                    format!(" one of [{}]", param.values.join(", "))
                };
                let _ = writeln!(
                    out,
                    "    {}: {kind}{values} ({requirement}) — {}",
                    param.name, param.doc
                );
            }
        }
        out
    }
}

impl Catalog {
    /// A JSON Schema that only a well-formed answer from the planner can
    /// satisfy: either a plan built from these parts, with exactly their
    /// parameter names and values of the right shape, or a refusal with a
    /// reason.
    ///
    /// The model server turns it into a grammar and samples only tokens the
    /// grammar allows. A part that does not exist, a parameter it does not
    /// take, or JSON that does not close cannot be generated at all, which
    /// is a stronger guarantee than any instruction in a prompt. It is not a
    /// substitute for [`Catalog::resolve`]: a schema checks shape, and paths
    /// still get the full validation there.
    ///
    /// The refusal is a first-class answer on purpose. A planner offered only
    /// the plan shape has to plan something, and a confident plan for a
    /// request the parts cannot satisfy is the failure that matters most.
    pub fn plan_schema(&self) -> serde_json::Value {
        use serde_json::json;

        let mut every = Vec::new();
        let mut can_start = Vec::new();
        for part in self.parts.values() {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for param in &part.params {
                properties.insert(param.name.clone(), param_schema(param));
                if param.required {
                    required.push(param.name.clone());
                }
            }
            let step = json!({
                "type": "object",
                "properties": {
                    "part": {"const": part.name},
                    "args": {
                        "type": "object",
                        "properties": properties,
                        "required": required,
                        "additionalProperties": false,
                    },
                },
                "required": ["part", "args"],
                "additionalProperties": false,
            });
            // A timer runs the steps before it, so one in first place would
            // schedule nothing.
            if part.exec.kind != crate::manifest::ExecKind::Timer {
                can_start.push(step.clone());
            }
            every.push(step);
        }

        // A plan of n steps is a tuple: a part that can start, then any parts.
        // Spelled as one tuple per length because llama.cpp's converter
        // enforces `items` as a tuple but ignores `prefixItems` and
        // `additionalItems`; with those, Gemma 4 E2B still put `schedule`
        // first in one sample in three.
        let plans: Vec<serde_json::Value> = (1..=MAX_STEPS)
            .map(|length| {
                let mut items = vec![json!({"$ref": "#/$defs/first"})];
                items.extend((1..length).map(|_| json!({"$ref": "#/$defs/step"})));
                json!({"type": "array", "items": items, "minItems": length, "maxItems": length})
            })
            .collect();

        json!({
            "$defs": {
                "first": {"anyOf": can_start},
                "step": {"anyOf": every},
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"steps": {"anyOf": plans}},
                    "required": ["steps"],
                    "additionalProperties": false,
                },
                {
                    "type": "object",
                    "properties": {
                        "refuse": {"type": "string", "minLength": 1, "maxLength": 300},
                    },
                    "required": ["refuse"],
                    "additionalProperties": false,
                },
            ],
        })
    }
}

/// The longest plan the schema allows. Today's plans are three steps.
const MAX_STEPS: usize = 6;

/// Arguments are strings in a composition; each type narrows which strings.
fn param_schema(param: &crate::manifest::Param) -> serde_json::Value {
    use crate::manifest::ParamType;
    use serde_json::json;
    match param.kind {
        ParamType::Enum => json!({"type": "string", "enum": param.values}),
        ParamType::Bool => json!({"type": "string", "enum": ["true", "false"]}),
        ParamType::Time => json!({"type": "string", "pattern": "^([01][0-9]|2[0-3]):[0-5][0-9]$"}),
        ParamType::Integer => json!({"type": "string", "pattern": "^-?[0-9]{1,9}$"}),
        // Absolute or home-relative; `resolve` does the real checking. The
        // class must exclude `"` and `\`: llama.cpp compiles a pattern into
        // the string's grammar as written, and `.*` there lets the model end
        // the string early and smuggle in a key the schema forbids. Measured:
        // `[^\u0000]` let Gemma 4 add `"format": "json"` to a snapshot.
        ParamType::Path => json!({"type": "string", "pattern": r#"^[/~][^"\\]{0,255}$"#}),
        ParamType::Text => json!({"type": "string", "maxLength": 200}),
    }
}

/// Resolve a binary name on PATH. No dependency needed for what is a loop over
/// PATH entries plus an executable-bit check.
fn which(binary: &str) -> Option<std::path::PathBuf> {
    if binary.contains('/') {
        let direct = std::path::PathBuf::from(binary);
        return direct.is_file().then_some(direct);
    }
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_plan_schema_names_every_part_and_exactly_its_parameters() {
        let catalog = super::Catalog::builtin().unwrap();
        let schema = catalog.plan_schema();
        let steps = schema["$defs"]["step"]["anyOf"].as_array().unwrap();
        assert_eq!(steps.len(), catalog.len());

        let schedule = steps
            .iter()
            .find(|s| s["properties"]["part"]["const"] == "schedule")
            .unwrap();
        let args = &schedule["properties"]["args"];
        assert_eq!(
            args["additionalProperties"], false,
            "no invented parameters"
        );
        assert_eq!(args["required"], serde_json::json!(["at"]));
        assert_eq!(
            args["properties"]["frequency"]["enum"],
            serde_json::json!(["hourly", "daily", "weekly"])
        );
        assert!(args["properties"].get("time").is_none());

        // A path pattern that admits a quote lets the model close the string
        // and add keys the schema forbids.
        let snapshot = steps
            .iter()
            .find(|s| s["properties"]["part"]["const"] == "snapshot")
            .unwrap();
        let pattern = snapshot["properties"]["args"]["properties"]["source"]["pattern"]
            .as_str()
            .unwrap();
        assert!(pattern.contains(r#"[^"\\]"#), "{pattern}");

        // A timer cannot open a plan; everything else can.
        let first: Vec<&str> = schema["$defs"]["first"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["properties"]["part"]["const"].as_str().unwrap())
            .collect();
        assert!(!first.contains(&"schedule"), "{first:?}");
        assert!(first.contains(&"snapshot"));

        // One tuple per length, each opening with a part that can start.
        let plans = schema["oneOf"][0]["properties"]["steps"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(plans.len(), super::MAX_STEPS);
        for (n, plan) in plans.iter().enumerate() {
            let items = plan["items"].as_array().unwrap();
            assert_eq!(items.len(), n + 1);
            assert_eq!(items[0]["$ref"], "#/$defs/first");
        }

        let refuse = &schema["oneOf"][1];
        assert_eq!(refuse["required"], serde_json::json!(["refuse"]));
    }

    use super::*;

    #[test]
    fn builtin_parts_load_and_validate() {
        let catalog = Catalog::builtin().expect("shipped manifests must be valid");
        assert_eq!(
            catalog.names(),
            vec!["schedule", "snapshot", "verify-restore"]
        );
    }

    #[test]
    fn an_unknown_part_lists_the_real_ones() {
        let catalog = Catalog::builtin().unwrap();
        let err = catalog.get("backup-everything").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("backup-everything"), "{text}");
        assert!(
            text.contains("snapshot"),
            "retry prompt needs the real list: {text}"
        );
    }

    #[test]
    fn the_prompt_rendering_is_byte_stable() {
        // Unstable ordering here would silently destroy KV cache reuse, since
        // this block sits in the cacheable prefix.
        let catalog = Catalog::builtin().unwrap();
        assert_eq!(catalog.render_for_prompt(), catalog.render_for_prompt());
    }

    #[test]
    fn the_prompt_rendering_names_parts_and_parameters() {
        let rendered = Catalog::builtin().unwrap().render_for_prompt();
        assert!(rendered.contains("snapshot"));
        assert!(rendered.contains("source: path (required)"), "{rendered}");
        assert!(rendered.contains("default daily"), "{rendered}");
    }

    #[test]
    fn required_binaries_are_checked_against_this_machine() {
        let catalog = Catalog::builtin().unwrap();
        let snapshot = catalog.get("snapshot").unwrap();
        // cp is coreutils: present on every Ubuntu install, minimal included.
        assert!(
            catalog.missing_binaries(snapshot).is_empty(),
            "snapshot must only need binaries that are always present"
        );
    }

    #[test]
    fn a_part_needing_something_absent_reports_it() {
        let text = r#"
            name = "needs-nothing-real"
            summary = "s"
            version = "1.0"
            requires = ["definitely-not-installed-xyzzy"]
            [exec]
            argv = []
        "#;
        let part = crate::manifest::Part::parse(text, "t.toml").unwrap();
        let catalog = Catalog::builtin().unwrap();
        assert_eq!(
            catalog.missing_binaries(&part),
            vec!["definitely-not-installed-xyzzy"]
        );
    }

    #[test]
    fn a_missing_parts_directory_is_not_an_error() {
        let mut catalog = Catalog::builtin().unwrap();
        let loaded = catalog
            .load_dir(FsPath::new("/nonexistent/omnia/parts"))
            .unwrap();
        assert_eq!(loaded, 0);
        assert_eq!(catalog.len(), 3, "builtins survive");
    }
}
